//! Runtime values, one variant per Java class a Nextflow script can see.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

mod cell;
mod class;
mod compare;
mod format;
mod key;
mod object;
mod operators;
mod path;
mod range;
pub mod tree;

use std::cell::RefCell;
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};

use crate::exception::Exception;
use crate::lowered::{Code, Module};
use crate::number::Number;

pub use cell::{ListCell, MapCell};
pub use class::{assignable, class_text, qualified_class_name, simple_class_name};
pub use compare::Relation;
pub use key::Key;
pub use object::{DAYS, JsonOptions, Native, Object, State, Time, Workflow};
pub use operators::Operator;
pub use path::PathValue;
pub(crate) use path::query_start;
pub use range::{Range, RangeClass};

/// A value of a running script. Lists, maps and sets are shared: a change through one holder
/// is visible to all, as in Groovy.
#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Boolean(bool),
    Number(Number),
    /// `java.lang.Character`, a UTF-16 code unit, from `as char`.
    Character(u16),
    String(Rc<str>),
    /// A GString written inside the `${...}` of another GString, which Nextflow does not turn
    /// into a `String`. It prints like its text, but is never Java-equal to a `String`.
    GString(Rc<str>),
    List(Rc<crate::value::ListCell>),
    Map(Rc<crate::value::MapCell>),
    Set(Rc<RefCell<Set>>),
    /// A `Map.Entry`, as `find` and `each` on a map give it.
    MapEntry(Rc<(Value, Value)>),
    /// `nextflow.util.MemoryUnit`: a byte count that is never negative.
    MemoryUnit(i64),
    /// `nextflow.util.Duration`: a millisecond count that is never negative.
    Duration(i64),
    /// `java.util.Date`: milliseconds since 1970, shown in the local time zone.
    Date(i64),
    Closure(Rc<Closure>),
    /// A thrown and caught exception, as `catch (e)` binds it.
    Exception(Rc<Exception>),
    /// `java.lang.Class`, by the fully qualified name of the class.
    Class(Rc<str>),
    /// An object of a Java class that uwe stands in for.
    Object(Rc<RefCell<Object>>),
    /// `java.util.regex.Pattern`, from `~'text'`.
    Pattern(Rc<crate::regex::Pattern>),
    /// `java.util.regex.Matcher`, from `text =~ pattern`.
    Matcher(Rc<crate::regex::Matcher>),
    /// `java.nio.file.Path`, from `file()` and path operations.
    Path(Rc<PathValue>),
    /// A channel of the dataflow network, by its number in the network.
    Channel(ChannelId),
    /// The outputs of a process or workflow call.
    ChannelOut(Rc<ChannelOut>),
    /// A process or workflow of a script used as a value, as in `FASTQC.out`.
    Definition(Rc<DefinitionRef>),
    /// A namespace whose methods the host provides, like `channel` or `log`.
    Namespace(Rc<str>),
    /// An operator called without a receiver, applied to the channel piped into it:
    /// `ch | map { ... }`.
    Operator(Rc<(Rc<str>, Vec<Value>)>),
}

/// The number of a channel in the dataflow network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChannelId(pub u32);

/// The outputs of a process or workflow call, by position and by `emit` name.
#[derive(Debug)]
pub struct ChannelOut {
    pub values: Vec<Value>,
    pub names: Vec<Option<Rc<str>>>,
}

/// A process or workflow of a script.
#[derive(Debug)]
pub struct DefinitionRef {
    pub module: Rc<Module>,
    pub name: Rc<str>,
}

/// A closure: its code, the script it belongs to, and the variables it captured.
pub struct Closure {
    pub code: Rc<Code>,
    pub module: Rc<Module>,
    pub captured: Vec<Rc<RefCell<Value>>>,
}

impl std::fmt::Debug for Closure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Closure({})", self.code.name)
    }
}

#[derive(Clone, Debug)]
pub struct List {
    pub kind: ListKind,
    pub items: Vec<Value>,
    /// The bounds of a range, whose exact numeric elements may not yet be materialized.
    pub range: Option<Rc<Range>>,
    /// Groovy's `withDefault`: the closure that gives the element of an index past the end.
    pub default: Option<Rc<Closure>>,
}

impl List {
    pub fn new(kind: ListKind, items: Vec<Value>) -> Self {
        Self {
            kind,
            items,
            range: None,
            default: None,
        }
    }
}

impl Drop for List {
    fn drop(&mut self) {
        if self.items.iter().any(nested) {
            release(std::mem::take(&mut self.items));
        }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        if self.entries.values().any(nested) {
            let entries = std::mem::take(&mut self.entries);
            release(entries.into_values().collect());
        }
    }
}

/// Runs a recursive step over a value on a stack that grows as needed, so that deeply nested
/// lists and maps cannot overflow it.
pub(crate) fn deep<R>(step: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(64 << 10, 8 << 20, step)
}

fn nested(value: &Value) -> bool {
    matches!(value, Value::List(_) | Value::Map(_))
}

/// Frees nested lists and maps one after another instead of within each other, so that deep
/// nesting cannot overflow the stack.
fn release(mut pending: Vec<Value>) {
    while let Some(value) = pending.pop() {
        match value {
            Value::List(list) => {
                if let Ok(cell) = Rc::try_unwrap(list) {
                    pending.append(&mut cell.into_inner().items);
                }
            }
            Value::Map(map) => {
                if let Ok(cell) = Rc::try_unwrap(map) {
                    let entries = std::mem::take(&mut cell.into_inner().entries);
                    pending.extend(entries.into_values());
                }
            }
            _ => {}
        }
    }
}

/// The Java classes behind a list; they differ in class name, equality and what they allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    /// `java.util.ArrayList`, from list literals and most methods.
    ArrayList,
    /// `nextflow.util.ArrayTuple`, which rejects adding, removing and setting elements.
    Tuple,
    /// `java.util.LinkedList`, from `file()` with a glob.
    LinkedList,
    /// `String[]`, from `split`. Java arrays are only equal to themselves.
    Array,
    /// A range, like `1..3`, which cannot change.
    Range,
    /// `nextflow.util.BlankSeparatedList`: the files of one task input, which Java's
    /// `toString()` joins with spaces.
    BlankSeparated,
    /// A `java.util.stream.Stream`, from `Matcher.results()`, whose `count()` is a `Long`.
    Stream,
}

#[derive(Clone, Debug)]
pub struct Map {
    pub kind: MapKind,
    pub entries: IndexMap<Key, Value>,
    /// From `withDefault { }`: makes the value of a key that the map lacks when it is read.
    pub default: Option<Rc<Closure>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    /// `java.util.LinkedHashMap`, from map literals; keeps insertion order.
    LinkedHashMap,
    /// `nextflow.util.RecordMap`, which rejects `put`, `remove` and `clear`.
    Record,
    /// `java.util.TreeMap`, from `sort()`; keeps its keys sorted.
    TreeMap,
    /// `nextflow.processor.LazyMap`, the `task.ext` map: reading a closure value calls it
    /// with the task's variables in scope.
    Lazy,
    /// `nextflow.processor.TaskConfig`, `task` while the settings of a task are computed:
    /// reading a setting computes it then.
    Task,
    /// `nextflow.config.ConfigMap`, a `LinkedHashMap` of the config, like a map in params.
    Config,
}

#[derive(Clone, Debug)]
pub struct Set {
    pub kind: SetKind,
    pub items: IndexSet<Key>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetKind {
    /// `java.util.LinkedHashSet`, from `as Set`; keeps insertion order.
    LinkedHashSet,
    /// `java.util.HashSet`, from `toSet()`; iterates in Java's hash table order. It has the
    /// size of its table, which doubles when the set gets more than three quarters full.
    HashSet(usize),
    /// `java.util.TreeSet`, which keeps its items sorted.
    TreeSet,
}

impl Set {
    /// Adds an item, if the set does not have it: at the end, or for a `HashSet` in the
    /// order of Java's table. Within a bucket, Java keeps the items in the order they came.
    pub fn add(&mut self, item: Value) -> bool {
        if !self.items.insert(Key(item)) {
            return false;
        }
        if let SetKind::HashSet(capacity) = &mut self.kind {
            if self.items.len() as f64 > 0.75 * *capacity as f64 {
                *capacity *= 2;
            }
            let mask = *capacity - 1;
            let bucket = |key: &Key| {
                let hash = key.0.java_hash() as u32;
                ((hash ^ (hash >> 16)) as usize) & mask
            };
            self.items.sort_by(|a, b| bucket(a).cmp(&bucket(b)));
        }
        if self.kind == SetKind::TreeSet {
            self.items.sort_by(|a, b| a.0.number_aware_compare(&b.0));
        }
        true
    }
}

impl Value {
    pub fn string(text: impl Into<Rc<str>>) -> Value {
        Value::String(text.into())
    }

    pub fn integer(value: i32) -> Value {
        Value::Number(Number::Integer(value))
    }

    /// A new `ArrayList`.
    pub fn list(items: Vec<Value>) -> Value {
        Value::List(Rc::new(crate::value::ListCell::new(List::new(
            ListKind::ArrayList,
            items,
        ))))
    }

    /// A new `LinkedHashMap`; a later entry with an equal key replaces the value in place.
    pub fn map(entries: impl IntoIterator<Item = (Value, Value)>) -> Value {
        let entries = entries
            .into_iter()
            .map(|(key, value)| (Key(key), value))
            .collect();
        Value::Map(Rc::new(crate::value::MapCell::new(Map {
            kind: MapKind::LinkedHashMap,
            entries,
            default: None,
        })))
    }

    /// A new `LinkedHashSet`.
    pub fn set(items: impl IntoIterator<Item = Value>) -> Value {
        Value::Set(Rc::new(RefCell::new(Set {
            kind: SetKind::LinkedHashSet,
            items: items.into_iter().map(Key).collect(),
        })))
    }

    /// The simple name of the Java class, as `getClass().getSimpleName()` gives it.
    pub fn class_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Boolean(_) => "Boolean",
            Value::Number(number) => number.class_name(),
            Value::Character(_) => "Character",
            Value::String(_) => "String",
            Value::GString(_) => "GStringImpl",
            Value::List(list) => match list.peek().kind {
                ListKind::ArrayList => "ArrayList",
                ListKind::Tuple => "ArrayTuple",
                ListKind::LinkedList => "LinkedList",
                ListKind::Array => "String[]",
                ListKind::BlankSeparated => "BlankSeparatedList",
                ListKind::Stream => "Head",
                ListKind::Range => list
                    .peek()
                    .range
                    .as_ref()
                    .map_or("IntRange", |r| r.class.name()),
            },
            Value::Map(map) => match map.borrow().kind {
                MapKind::LinkedHashMap => "LinkedHashMap",
                MapKind::Record => "RecordMap",
                MapKind::TreeMap => "TreeMap",
                MapKind::Lazy => "LazyMap",
                MapKind::Task => "TaskConfig",
                MapKind::Config => "ConfigMap",
            },
            Value::Set(set) => match set.borrow().kind {
                SetKind::LinkedHashSet => "LinkedHashSet",
                SetKind::HashSet(_) => "HashSet",
                SetKind::TreeSet => "TreeSet",
            },
            Value::MapEntry(_) => "Entry",
            Value::MemoryUnit(_) => "MemoryUnit",
            Value::Duration(_) => "Duration",
            Value::Date(_) => "Date",
            Value::Closure(_) => "Closure",
            Value::Exception(exception) => exception.class,
            Value::Class(_) => "Class",
            Value::Object(object) => super::value::simple_class_name(object.borrow().class),
            Value::Pattern(_) => "Pattern",
            Value::Matcher(_) => "Matcher",
            Value::Path(path) => match path.scheme() {
                "file" => "UnixPath",
                "s3" => "S3Path",
                _ => "XPath",
            },
            Value::Channel(_) => "DataflowBroadcast",
            Value::ChannelOut(_) => "ChannelOut",
            Value::Definition(_) => "ProcessDef",
            Value::Namespace(_) => "Namespace",
            Value::Operator(_) => "OpCall",
        }
    }

    /// The fully qualified Java class name, as error messages show it.
    pub fn java_class_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Boolean(_) => "java.lang.Boolean",
            Value::Number(number) => number.java_class(),
            Value::Character(_) => "java.lang.Character",
            Value::String(_) => "java.lang.String",
            Value::GString(_) => "org.codehaus.groovy.runtime.GStringImpl",
            Value::List(list) => match list.peek().kind {
                ListKind::ArrayList => "java.util.ArrayList",
                ListKind::Tuple => "nextflow.util.ArrayTuple",
                ListKind::LinkedList => "java.util.LinkedList",
                ListKind::Array => "[Ljava.lang.String;",
                ListKind::BlankSeparated => "nextflow.util.BlankSeparatedList",
                ListKind::Stream => "java.util.stream.ReferencePipeline$Head",
                ListKind::Range => match list.peek().range.as_ref().map(|range| range.class) {
                    Some(RangeClass::Number) => "groovy.lang.NumberRange",
                    Some(RangeClass::Object) => "groovy.lang.ObjectRange",
                    Some(RangeClass::Empty) => "groovy.lang.EmptyRange",
                    _ => "groovy.lang.IntRange",
                },
            },
            Value::Map(map) => match map.borrow().kind {
                MapKind::LinkedHashMap => "java.util.LinkedHashMap",
                MapKind::Record => "nextflow.util.RecordMap",
                MapKind::TreeMap => "java.util.TreeMap",
                MapKind::Lazy => "nextflow.processor.LazyMap",
                MapKind::Task => "nextflow.processor.TaskConfig",
                MapKind::Config => "nextflow.config.ConfigMap",
            },
            Value::Set(set) => match set.borrow().kind {
                SetKind::LinkedHashSet => "java.util.LinkedHashSet",
                SetKind::HashSet(_) => "java.util.HashSet",
                SetKind::TreeSet => "java.util.TreeSet",
            },
            Value::MapEntry(_) => "java.util.LinkedHashMap$Entry",
            Value::MemoryUnit(_) => "nextflow.util.MemoryUnit",
            Value::Duration(_) => "nextflow.util.Duration",
            Value::Date(_) => "java.util.Date",
            Value::Closure(_) => "groovy.lang.Closure",
            Value::Exception(exception) => exception.qualified_class(),
            Value::Class(_) => "java.lang.Class",
            Value::Object(object) => object.borrow().class,
            Value::Pattern(_) => "java.util.regex.Pattern",
            Value::Matcher(_) => "java.util.regex.Matcher",
            Value::Path(path) => match path.scheme() {
                "file" => "sun.nio.fs.UnixPath",
                "s3" => "nextflow.cloud.aws.nio.S3Path",
                _ => "nextflow.file.http.XPath",
            },
            Value::Channel(_) => "groovyx.gpars.dataflow.DataflowBroadcast",
            Value::ChannelOut(_) => "nextflow.script.ChannelOut",
            Value::Definition(_) => "nextflow.script.ProcessDef",
            Value::Namespace(_) => "nextflow.Channel",
            Value::Operator(_) => "nextflow.extension.OpCall",
        }
    }

    /// The key of a group key from `groupKey`, which the group key stands for.
    pub fn group_target(&self) -> Option<Value> {
        let Value::Object(object) = self else {
            return None;
        };
        match &object.borrow().state {
            State::GroupKey(target, _) => Some(target.clone()),
            _ => None,
        }
    }

    /// Groovy truth, as `if`, `!`, `&&`, `||` and `?:` see the value.
    pub fn truth(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Boolean(value) => *value,
            Value::Number(number) => {
                let value = number.to_f64();
                value != 0.0 && !value.is_nan()
            }
            Value::String(text) | Value::GString(text) => !text.is_empty(),
            // Groovy's `Character.asBoolean()` is false only for the character 0.
            Value::Character(unit) => *unit != 0,
            Value::List(list) => !list.is_empty(),
            Value::Map(map) => !map.borrow().entries.is_empty(),
            Value::Set(set) => !set.borrow().items.is_empty(),
            Value::MapEntry(_) => true,
            Value::MemoryUnit(size) => *size != 0,
            Value::Duration(millis) => *millis != 0,
            Value::Date(_)
            | Value::Class(_)
            | Value::Object(_)
            | Value::Closure(_)
            | Value::Exception(_)
            | Value::Pattern(_)
            | Value::Path(_) => true,
            Value::Channel(_)
            | Value::ChannelOut(_)
            | Value::Definition(_)
            | Value::Namespace(_)
            | Value::Operator(_) => true,
            // Groovy's `Matcher.asBoolean()` is `find(0)`: the pattern occurs somewhere.
            Value::Matcher(matcher) => matcher.first.is_some(),
        }
    }
}
