//! The state of a run of a plan: which op instances wait, run or ended, the values they
//! bound, and the failures that fail the run.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Map, Value as Json};
use wir::{Kind, Status, Type, TypeDef, resolve};

use crate::control::Truth;
use crate::plan::{ControlPlan, Node, Plan, Source};
use crate::streams::Streams;

/// Where a node is in its run.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Waiting,
    /// Started, with its input values.
    Running(Map<String, Json>),
    /// Ended, with its output values when it succeeded.
    Ended(Status, Map<String, Json>),
}

/// What a source supplies.
#[derive(Clone, Debug, PartialEq)]
enum Supply {
    /// Not yet.
    Pending,
    Bound(Json),
    /// Closed empty: no value, which is not null.
    Empty,
    /// Never, since its producer did not succeed.
    Never,
}

/// Whether a waiting node can start.
enum Readiness {
    Wait,
    Omit,
    Ready(Map<String, Json>, HashSet<String>),
    /// A `dynamic` value does not fit the type of the input it reaches.
    Refuse(String),
}

/// The run of a plan.
pub struct Progress {
    pub plan: Plan,
    pub states: Vec<State>,
    /// The values of the inputs of the entry graph.
    pub inputs: Map<String, Json>,
    /// Optional entry inputs that the launch omitted without a default.
    pub omitted_inputs: HashSet<String>,
    /// Per-node input ports that arrived omitted without a default.
    omitted: Vec<HashSet<String>>,
    /// Why ops failed, for those failures that no dependency waits for.
    pub failures: Vec<String>,
    /// Whether a failed process lets its running rounds end instead of cancelling them.
    pub finishing: bool,
    defs: Vec<TypeDef>,
    /// The nodes that may handle a failure of a node with a status, once they succeed: a
    /// `handles` of theirs, or an `after` dependency on that status.
    candidates: HashMap<(usize, Status), Vec<usize>>,
    /// The failures that wait for their handlers: the node, its status and why.
    held: Vec<(usize, Status, String)>,
    /// Why ops inside a call failed, by call: the call reports them when it fails.
    inner: Vec<(usize, String)>,
    /// The outputs of ended nodes that closed empty.
    empty: HashSet<(usize, String)>,
    /// The nodes whose daemon is ready.
    pub daemons: HashSet<usize>,
    /// The streams of the run.
    pub streams: Streams,
    /// The nodes of each node's graph, and the nodes of the entry graph.
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    /// How many nodes of each node's graph ended.
    ended: Vec<usize>,
    /// The nodes whose readiness, or end, a change of each node may change.
    dependents: Vec<Vec<usize>>,
    /// The nodes to look at again, ready nodes held back while the run drains, the running
    /// calls that forward stream items, and the running and held rounds of limited maps.
    dirty: BTreeSet<usize>,
    deferred: BTreeSet<usize>,
    forwarding: BTreeSet<usize>,
    running: HashMap<usize, u32>,
    throttled: HashMap<usize, BTreeSet<usize>>,
    /// How many nodes the scheduler looked at, which bounds its work.
    pub visits: u64,
    /// How the formats of Files match beyond equal text, when the document says.
    pub formats: Option<std::sync::Arc<crate::formats::FormatCheck>>,
}

impl Progress {
    pub fn new(plan: Plan, defs: Vec<TypeDef>) -> Progress {
        let mut progress = Progress {
            states: vec![State::Waiting; plan.nodes.len()],
            plan,
            inputs: Map::new(),
            omitted_inputs: HashSet::new(),
            omitted: Vec::new(),
            failures: Vec::new(),
            finishing: false,
            defs,
            candidates: HashMap::new(),
            held: Vec::new(),
            inner: Vec::new(),
            empty: HashSet::new(),
            daemons: HashSet::new(),
            streams: Streams::default(),
            children: Vec::new(),
            roots: Vec::new(),
            ended: Vec::new(),
            dependents: Vec::new(),
            dirty: BTreeSet::new(),
            deferred: BTreeSet::new(),
            forwarding: BTreeSet::new(),
            running: HashMap::new(),
            throttled: HashMap::new(),
            visits: 0,
            formats: None,
        };
        progress.adopt(0);
        progress
    }

    /// Whether a value fits a type, with the formats of the run.
    fn fits(&self, value: &Json, r#type: &Type) -> bool {
        match &self.formats {
            None => wir::fits(value, r#type, &self.defs),
            Some(check) => {
                let formats = |found: &str, wanted: &str| check.matches(found, wanted);
                wir::fits_with(value, r#type, &self.defs, &formats)
            }
        }
    }

    pub fn node(&self, at: usize) -> &Node {
        &self.plan.nodes[at]
    }

    /// The input ports of `at` that arrived omitted without a default.
    pub fn omitted(&self, at: usize) -> &HashSet<String> {
        &self.omitted[at]
    }

    /// Takes in the nodes added to the plan from `from` on, like the rounds of a map.
    pub fn adopt(&mut self, from: usize) {
        let count = self.plan.nodes.len();
        self.states.resize(count, State::Waiting);
        self.omitted.resize(count, HashSet::new());
        self.children.resize(count, Vec::new());
        self.ended.resize(count, 0);
        self.dependents.resize(count, Vec::new());
        for at in from..count {
            let node = &self.plan.nodes[at];
            let mut sources: Vec<usize> = (node.inputs.iter())
                .filter_map(|(_, source)| match source {
                    Source::Output(source, _) | Source::Call(source, _) => Some(*source),
                    _ => None,
                })
                .collect();
            sources.extend(
                node.after
                    .iter()
                    .chain(&node.handles)
                    .map(|(source, _)| *source),
            );
            sources.extend(&node.members);
            if let Some(tree) = &node.depends {
                tested(tree, &mut sources);
            }
            match node.parent {
                Some(parent) => {
                    sources.push(parent);
                    self.children[parent].push(at);
                    self.dependents[at].push(parent);
                    self.dirty.insert(parent);
                }
                None => self.roots.push(at),
            }
            for source in sources.into_iter().filter(|source| *source != at) {
                self.dependents[source].push(at);
            }
            self.dirty.insert(at);
            let node = &self.plan.nodes[at];
            let handled = node.after.iter().chain(&node.handles);
            let failures =
                handled.flat_map(|(dependency, on)| on.iter().map(|status| (*dependency, *status)));
            for key in failures
                .filter(|(_, status)| matches!(status, Status::Failed | Status::Errored))
                .collect::<Vec<_>>()
            {
                self.candidates.entry(key).or_default().push(at);
            }
            // A status group that succeeds handles the failures it allows of its members.
            if let Kind::StatusGroup(group) = &node.op.kind {
                let allowed = (group.allow.iter())
                    .filter(|status| matches!(status, Status::Failed | Status::Errored));
                for status in allowed {
                    for member in &node.members {
                        self.candidates
                            .entry((*member, *status))
                            .or_default()
                            .push(at);
                    }
                }
            }
        }
    }

    /// The next node that can start, with its input values. On the way it ends the nodes
    /// that can no longer run and the calls whose graph ended. While `draining`, nothing
    /// starts.
    pub fn next(&mut self, draining: bool) -> Option<(usize, Map<String, Json>)> {
        if !draining {
            let deferred = std::mem::take(&mut self.deferred);
            self.dirty.extend(deferred);
        }
        loop {
            // Running calls forward the items of their streams until none moves.
            for at in self.forwarding.clone() {
                if self.forward(at) {
                    self.dirty.insert(at);
                }
            }
            if self.dirty.is_empty() {
                return None;
            }
            if let Some(started) = self.next_dirty(draining) {
                return Some(started);
            }
        }
    }

    /// Looks at the nodes to look at again until one can start, which it starts.
    fn next_dirty(&mut self, draining: bool) -> Option<(usize, Map<String, Json>)> {
        while let Some(at) = self.dirty.pop_first() {
            self.visits += 1;
            match &self.states[at] {
                State::Waiting => {}
                State::Running(_)
                    if matches!(self.node(at).op.kind, Kind::Call(_) | Kind::Branch(_)) =>
                {
                    self.end_call(at);
                    continue;
                }
                State::Running(_) if matches!(self.node(at).op.kind, Kind::Map(_)) => {
                    self.end_map(at);
                    continue;
                }
                _ => continue,
            }
            if let Some((map, most)) = self.limit(at)
                && self
                    .running
                    .get(&map)
                    .is_some_and(|running| *running >= most)
            {
                self.throttled.entry(map).or_default().insert(at);
                continue;
            }
            match self.readiness(at) {
                Readiness::Ready(..) if matches!(self.node(at).op.kind, Kind::StatusGroup(_)) => {
                    if let Some(status) = self.group_status(at) {
                        self.end(at, status, Map::new(), None);
                    }
                }
                Readiness::Wait => {}
                Readiness::Omit => self.end(at, Status::Omitted, Map::new(), None),
                Readiness::Ready(bound, omitted) if !draining => {
                    self.start(at, bound.clone(), omitted);
                    return Some((at, bound));
                }
                Readiness::Ready(..) => _ = self.deferred.insert(at),
                Readiness::Refuse(why) => self.end(at, Status::Failed, Map::new(), Some(why)),
            }
        }
        None
    }

    /// Starts a node with its input values.
    fn start(&mut self, at: usize, bound: Map<String, Json>, omitted: HashSet<String>) {
        self.states[at] = State::Running(bound);
        self.omitted[at] = omitted;
        if let Some((map, _)) = self.limit(at) {
            *self.running.entry(map).or_insert(0) += 1;
        }
        let node = self.node(at);
        if matches!(node.op.kind, Kind::Call(_) | Kind::Branch(_))
            && (node.op.outputs.iter()).any(|port| !port.flow.is_value())
        {
            self.forwarding.insert(at);
        }
        self.touch(at);
    }

    /// Marks the nodes that depend on a node to be looked at again.
    fn touch(&mut self, at: usize) {
        self.dirty.insert(at);
        self.dirty.extend(self.dependents[at].iter().copied());
    }

    /// Counts a node that ended, once, and frees its place in a limited map.
    fn count_end(&mut self, at: usize, before: &State) {
        if matches!(before, State::Ended(..)) {
            return;
        }
        self.forwarding.remove(&at);
        if let Some(parent) = self.node(at).parent {
            self.ended[parent] += 1;
        }
        if let (State::Running(_), Some((map, most))) = (before, self.limit(at)) {
            if let Some(running) = self.running.get_mut(&map) {
                *running = running.saturating_sub(1);
            }
            let held = self.throttled.entry(map).or_default();
            for _ in 0..most {
                let Some(next) = held.pop_first() else { break };
                self.dirty.insert(next);
            }
        }
        self.touch(at);
    }

    /// A daemon is ready: its control result holds before it ends.
    pub fn ready_daemon(&mut self, at: usize) {
        self.daemons.insert(at);
        self.touch(at);
    }

    /// The map whose `parallelism` limits a node, when it is a round of one, with the limit.
    fn limit(&self, at: usize) -> Option<(usize, u32)> {
        let parent = self.node(at).parent?;
        match &self.node(parent).op.kind {
            Kind::Map(map) => Some((parent, map.parallelism?)),
            _ => None,
        }
    }

    /// The ordinal of the innermost round that holds a node, 0 outside rounds.
    pub fn round_index(&self, at: usize) -> u64 {
        let mut node = Some(at);
        while let Some(at) = node {
            if let Some(ordinal) = self.node(at).ordinal {
                return ordinal;
            }
            node = self.node(at).parent;
        }
        0
    }

    /// Why the ops inside a call or a round failed, joined.
    pub fn reasons(&self, at: usize) -> String {
        let reasons: Vec<&str> = (self.inner.iter())
            .filter(|(call, _)| *call == at)
            .map(|(_, why)| why.as_str())
            .collect();
        reasons.join("; ")
    }

    /// Cancels a node and every node below it that has not ended, without failing the run.
    pub fn cancel(&mut self, at: usize) {
        for child in self.children[at].clone() {
            self.cancel(child);
        }
        if !matches!(self.states[at], State::Ended(..)) {
            let before = std::mem::replace(
                &mut self.states[at],
                State::Ended(Status::Cancelled, Map::new()),
            );
            self.close_streams(at, Status::Cancelled, None);
            self.count_end(at, &before);
        }
    }

    /// The nodes of the graph of a node, or of the entry graph.
    pub fn children(&self, at: Option<usize>) -> &[usize] {
        match at {
            Some(at) => &self.children[at],
            None => &self.roots,
        }
    }

    /// Whether an output of an ended node closed empty.
    pub fn closed_empty(&self, at: usize, port: &str) -> bool {
        self.empty.contains(&(at, port.to_owned()))
    }

    /// Ends a node whose outputs `empty` closed empty, with the values of its other outputs.
    pub fn end_with(
        &mut self,
        at: usize,
        status: Status,
        values: Map<String, Json>,
        empty: Vec<String>,
    ) {
        self.empty.extend(empty.into_iter().map(|port| (at, port)));
        self.end(at, status, values, None);
    }

    /// Ends a node. A failure that no dependency waits for fails the run; one inside a call
    /// fails the call instead.
    pub fn end(
        &mut self,
        at: usize,
        status: Status,
        values: Map<String, Json>,
        why: Option<String>,
    ) {
        let before = std::mem::replace(&mut self.states[at], State::Ended(status, values));
        self.close_streams(at, status, why.as_deref());
        self.count_end(at, &before);
        if matches!(status, Status::Failed | Status::Errored) {
            let why = why.unwrap_or_else(|| format!("op {} failed", self.node(at).path));
            self.held.push((at, status, why));
        }
        self.settle();
    }

    /// Drops the held failures that a handler handled by succeeding, and records those whose
    /// handlers all ended otherwise: a failure that no op handles fails the run, or its call.
    fn settle(&mut self) {
        let held = std::mem::take(&mut self.held);
        for (at, status, why) in held {
            let handlers = self
                .candidates
                .get(&(at, status))
                .cloned()
                .unwrap_or_default();
            let ended = |node: &usize| match &self.states[*node] {
                State::Ended(status, _) => Some(*status),
                _ => None,
            };
            if handlers
                .iter()
                .any(|node| ended(node) == Some(Status::Succeeded))
            {
                continue;
            }
            if !handlers.iter().all(|node| ended(node).is_some()) {
                self.held.push((at, status, why));
                continue;
            }
            match self.node(at).parent {
                Some(call) => self.inner.push((call, why)),
                None => self.failures.push(why),
            }
        }
    }

    /// Whether an unhandled failure will fail the run once running ops end.
    pub fn failing(&self) -> bool {
        !self.failures.is_empty() || self.inner.iter().any(|(call, _)| self.fatal_call(*call))
    }

    /// Moves fatal inner failures into `failures` when finishing before a call could close.
    pub fn promote_inner(&mut self) {
        if !self.failures.is_empty() {
            return;
        }
        let fatal: Vec<String> = self
            .inner
            .iter()
            .filter(|(call, _)| self.fatal_call(*call))
            .map(|(_, why)| why.clone())
            .collect();
        self.failures.extend(fatal);
    }

    fn fatal_call(&self, mut call: usize) -> bool {
        loop {
            if matches!(self.node(call).op.kind, Kind::Map(ref map) if map.min_success.is_some()) {
                return false;
            }
            if self.candidates.contains_key(&(call, Status::Failed)) {
                return false;
            }
            match self.node(call).parent {
                Some(parent) => call = parent,
                None => return true,
            }
        }
    }

    /// The values of the outputs of the entry graph, without those that closed empty, or the
    /// first one that has none. A `dynamic` value must fit the type of its port in `ports`.
    pub fn outputs(&self, ports: &[wir::Port]) -> Result<Map<String, Json>, String> {
        let mut values = Map::new();
        for (port, source) in &self.plan.outputs {
            let typed = ports.iter().find(|item| item.name == *port);
            if typed.is_some_and(|item| !item.flow.is_value()) {
                values.insert(port.clone(), self.stream_output(port, source)?);
                continue;
            }
            match self.value(source) {
                Supply::Empty => {}
                Supply::Bound(value) => {
                    let typed = ports.iter().find(|item| item.name == *port);
                    if let Some(typed) = typed.filter(|_| self.unchecked(source))
                        && !self.fits(&value, &typed.r#type)
                    {
                        return Err(format!("the output {port} does not fit its type"));
                    }
                    values.insert(port.clone(), value);
                }
                _ => return Err(format!("the output {port} has no value")),
            }
        }
        Ok(values)
    }

    /// Whether a source gives values that nothing checked: those of `dynamic` ports.
    fn unchecked(&self, source: &Source) -> bool {
        let Source::Output(node, port) = source else {
            return false;
        };
        let ports = &self.node(*node).op.outputs;
        let typed = ports.iter().find(|item| item.name == *port);
        typed.is_some_and(|item| holds_dynamic(&item.r#type, &self.defs))
    }

    fn readiness(&self, at: usize) -> Readiness {
        let node = self.node(at);
        if let Some(parent) = node.parent {
            match &self.states[parent] {
                State::Waiting => return Readiness::Wait,
                State::Ended(..) => return Readiness::Omit,
                State::Running(_) => {}
            }
        }
        for (dependency, on) in &node.after {
            match &self.states[*dependency] {
                State::Ended(status, _) if on.contains(status) => {}
                State::Ended(..) => return Readiness::Omit,
                _ => return Readiness::Wait,
            }
        }
        match node.depends.as_ref().map(|tree| self.control(tree)) {
            Some(Truth::Pending) => return Readiness::Wait,
            Some(Truth::False) => return Readiness::Omit,
            Some(Truth::True) | None => {}
        }
        let mut bound = Map::new();
        let mut omitted = HashSet::new();
        for (port, source) in &node.inputs {
            let declared = node.op.inputs.iter().find(|item| item.name == *port);
            if declared.is_some_and(|item| !item.flow.is_value()) {
                match self.stream_ready(source) {
                    Ok(Some(())) => continue,
                    Ok(None) => return Readiness::Wait,
                    Err(()) => return Readiness::Omit,
                }
            }
            let value = match self.value(source) {
                Supply::Bound(value) => value,
                Supply::Pending => return Readiness::Wait,
                // An op that takes an empty value sees no value for it.
                Supply::Empty if takes_empty(&node.op.kind) => continue,
                Supply::Empty | Supply::Never => return Readiness::Omit,
            };
            let mut port_omitted = self.source_omitted(source);
            let value = match node.op.inputs.iter().find(|item| item.name == *port) {
                Some(item) => {
                    let value = match (value, &item.default) {
                        (Json::Null, Some(default)) => {
                            port_omitted = false;
                            default.clone()
                        }
                        (value, _) => value,
                    };
                    let value = widen(value, &item.r#type, &self.defs);
                    // With ontologies, the verifier left the formats of Files to the run.
                    let formats = self.formats.is_some() && holds_format(&item.r#type, &self.defs);
                    if (formats || self.unchecked(source)) && !self.fits(&value, &item.r#type) {
                        let path = &node.path;
                        return Readiness::Refuse(format!(
                            "op {path}: input {port} does not fit its type"
                        ));
                    }
                    value
                }
                None => value,
            };
            if port_omitted {
                omitted.insert(port.clone());
            }
            bound.insert(port.clone(), value);
        }
        for (port, default) in &node.defaults {
            if bound.get(port).is_none_or(Json::is_null) {
                bound.insert(port.clone(), default.clone());
                omitted.remove(port);
            }
        }
        Readiness::Ready(bound, omitted)
    }

    /// Whether a source carried no supplied value rather than an explicit value (including null).
    fn source_omitted(&self, source: &Source) -> bool {
        match source {
            Source::Input(name) => {
                self.omitted_inputs.contains(name) || !self.inputs.contains_key(name)
            }
            Source::Null => true,
            Source::Value(_) | Source::Output(..) => false,
            Source::Call(call, port) => self
                .omitted
                .get(*call)
                .is_some_and(|ports| ports.contains(port)),
        }
    }

    /// What a source supplies. An absent input of the entry graph, or of a running call, is
    /// null; an output that an ended node neither bound nor closed empty is never bound.
    fn value(&self, source: &Source) -> Supply {
        match source {
            Source::Input(name) => {
                Supply::Bound(self.inputs.get(name).cloned().unwrap_or_default())
            }
            Source::Null => Supply::Bound(Json::Null),
            Source::Value(value) => Supply::Bound(value.clone()),
            Source::Call(call, port) => match &self.states[*call] {
                State::Running(bound) => {
                    Supply::Bound(bound.get(port).cloned().unwrap_or_default())
                }
                _ => Supply::Pending,
            },
            Source::Output(node, port) => match &self.states[*node] {
                // A skipped branch binds null to its outputs.
                State::Ended(Status::Succeeded | Status::Skipped, values) => match values.get(port)
                {
                    Some(value) => Supply::Bound(value.clone()),
                    None if self.empty.contains(&(*node, port.clone())) => Supply::Empty,
                    None => Supply::Never,
                },
                State::Ended(..) => Supply::Never,
                _ => Supply::Pending,
            },
        }
    }

    /// The value that an output of a node bound, else null.
    pub fn bound_output(&self, at: usize, port: &str) -> Json {
        match self.value(&Source::Output(at, port.to_owned())) {
            Supply::Bound(value) => value,
            _ => Json::Null,
        }
    }

    /// Ends a call once every op of its graph ended: it succeeds when none of them failed
    /// and every output of the graph is bound.
    pub fn end_call(&mut self, at: usize) -> bool {
        if !self.exports_ended(at) {
            return false;
        }
        if self.ended[at] < self.children[at].len() {
            return false;
        }
        self.forward(at);
        // Only a failure that no successful handler handled fails the call.
        let mut failed = self.inner.iter().any(|(call, _)| *call == at);
        let mut values = Map::new();
        let mut unfit = None;
        let mut empty = Vec::new();
        for (port, source) in &self.node(at).exports {
            let ports = &self.node(at).op.outputs;
            if ports
                .iter()
                .any(|item| item.name == *port && !item.flow.is_value())
            {
                continue;
            }
            match self.value(source) {
                Supply::Empty => empty.push(port.clone()),
                Supply::Bound(value) => {
                    let ports = &self.node(at).op.outputs;
                    let typed = ports.iter().find(|item| item.name == *port);
                    if let Some(typed) = typed.filter(|_| self.unchecked(source))
                        && !self.fits(&value, &typed.r#type)
                    {
                        let path = &self.node(at).path;
                        unfit = Some(format!("op {path}: output {port} does not fit its type"));
                    }
                    values.insert(port.clone(), value);
                }
                _ => failed = true,
            }
        }
        if let Some(why) = unfit {
            self.end(at, Status::Failed, Map::new(), Some(why));
            return true;
        }
        match failed {
            false => self.end_with(at, Status::Succeeded, values, empty),
            true => {
                let reasons: Vec<&str> = (self.inner.iter())
                    .filter(|(call, _)| *call == at)
                    .map(|(_, why)| why.as_str())
                    .collect();
                let message = match reasons.is_empty() {
                    true => format!(
                        "op {}: an output of its graph has no value",
                        self.node(at).path
                    ),
                    false => reasons.join("; "),
                };
                self.end(at, Status::Failed, Map::new(), Some(message));
            }
        }
        true
    }
}

impl Progress {
    /// Ends a map once every round ended: it succeeds when every round succeeded, or as many
    /// as `min_success`, with each output the array of the rounds' values in round order,
    /// nested by the map's shape. A round that did not succeed gives null.
    fn end_map(&mut self, at: usize) -> bool {
        if self.ended[at] < self.children[at].len() {
            return false;
        }
        let rounds = self.children[at].clone();
        let mut values: Vec<Option<&Map<String, Json>>> = Vec::new();
        for round in &rounds {
            match &self.states[*round] {
                State::Ended(Status::Succeeded, given) => values.push(Some(given)),
                State::Ended(..) => values.push(None),
                _ => return false,
            }
        }
        let least = match &self.node(at).op.kind {
            Kind::Map(map) => map.min_success.map_or(rounds.len(), |least| least as usize),
            _ => rounds.len(),
        };
        let succeeded = values.iter().flatten().count();
        if succeeded < least {
            let reasons: Vec<&str> = (self.inner.iter())
                .filter(|(map, _)| *map == at)
                .map(|(_, why)| why.as_str())
                .collect();
            let message = match reasons.is_empty() {
                true => format!("op {}: a round failed", self.node(at).path),
                false => reasons.join("; "),
            };
            self.end(at, Status::Failed, Map::new(), Some(message));
            return true;
        }
        let node = self.node(at);
        for (_, why) in self.inner.iter().filter(|(map, _)| *map == at) {
            tracing::warn!(op = %node.path, "a round failed: {why}");
        }
        let mut outputs = Map::new();
        let mut unfit = None;
        for port in &node.op.outputs {
            let items: Vec<Json> = (values.iter())
                .map(|given| given.and_then(|given| given.get(&port.name).cloned()))
                .map(Option::unwrap_or_default)
                .collect();
            let value = nest(&items, &node.shape);
            if succeeded < rounds.len() && !self.fits(&value, &port.r#type) {
                let (path, name) = (&node.path, &port.name);
                unfit = Some(format!(
                    "op {path}: a round failed, and output {name} takes no null"
                ));
                break;
            }
            outputs.insert(port.name.clone(), value);
        }
        match unfit {
            Some(why) => self.end(at, Status::Failed, Map::new(), Some(why)),
            None => self.end(at, Status::Succeeded, outputs, None),
        }
        true
    }
}

/// Whether an op kind runs on an empty value input.
fn takes_empty(kind: &Kind) -> bool {
    matches!(kind, Kind::Emit(_) | Kind::IfEmpty(_) | Kind::Process(_))
}

/// Values in round order as nested arrays of `shape`, one level per number.
fn nest(values: &[Json], shape: &[usize]) -> Json {
    match shape {
        [] | [_] => Json::Array(values.to_vec()),
        [count, rest @ ..] => {
            let size: usize = rest.iter().product();
            Json::Array(
                (0..*count)
                    .map(|index| nest(&values[index * size..(index + 1) * size], rest))
                    .collect(),
            )
        }
    }
}

/// Whether values of a type can hold parts of type `dynamic`.
fn holds_dynamic(r#type: &Type, defs: &[TypeDef]) -> bool {
    match resolve(r#type, defs) {
        Some(Type::Dynamic) => true,
        Some(Type::Optional(inner)) => holds_dynamic(inner, defs),
        Some(Type::Array(array)) => holds_dynamic(&array.items, defs),
        Some(Type::Map(map)) => holds_dynamic(&map.value, defs),
        Some(Type::Record(fields)) => {
            (fields.iter()).any(|field| holds_dynamic(&field.r#type, defs))
        }
        Some(Type::Union(items) | Type::Tuple(items)) => {
            items.iter().any(|item| holds_dynamic(item, defs))
        }
        _ => false,
    }
}

/// Whether a type holds a File with a format.
fn holds_format(r#type: &Type, defs: &[TypeDef]) -> bool {
    match resolve(r#type, defs) {
        Some(Type::File(file)) => file.format.is_some(),
        Some(Type::Optional(inner)) => holds_format(inner, defs),
        Some(Type::Array(array)) => holds_format(&array.items, defs),
        Some(Type::Map(map)) => holds_format(&map.value, defs),
        Some(Type::Record(fields)) => {
            (fields.iter()).any(|field| holds_format(&field.r#type, defs))
        }
        Some(Type::Union(items) | Type::Tuple(items)) => {
            items.iter().any(|item| holds_format(item, defs))
        }
        _ => false,
    }
}

/// An `int` value where a `float` is wanted becomes a float, also inside other values, and a
/// File whose type asks for secondary files lists them, none when it lists none, as in CWL.
pub fn widen(value: Json, r#type: &Type, defs: &[TypeDef]) -> Json {
    let Some(r#type) = resolve(r#type, defs) else {
        return value;
    };
    match (r#type, value) {
        (Type::File(file), Json::Object(mut object))
            if !file.secondary_files.is_empty()
                && object.get("class").and_then(Json::as_str) == Some("File") =>
        {
            object
                .entry("secondary_files")
                .or_insert_with(|| Json::Array(Vec::new()));
            Json::Object(object)
        }
        (Type::Union(members), value @ Json::Object(_)) if value["class"] == "File" => {
            let file = (members.iter())
                .find(|member| matches!(resolve(member, defs), Some(Type::File(_))));
            match file {
                Some(member) => widen(value, member, defs),
                None => value,
            }
        }
        (Type::Float, Json::Number(number)) if !number.is_f64() => {
            (number.as_f64()).map_or(Json::Number(number), Json::from)
        }
        (Type::Optional(inner), value) => widen(value, inner, defs),
        (Type::Array(array), Json::Array(items)) => Json::Array(
            items
                .into_iter()
                .map(|item| widen(item, &array.items, defs))
                .collect(),
        ),
        (Type::Map(map), Json::Object(object)) => Json::Object(
            (object.into_iter())
                .map(|(key, item)| (key, widen(item, &map.value, defs)))
                .collect(),
        ),
        (Type::Record(fields), Json::Object(object)) => Json::Object(
            (object.into_iter())
                .map(
                    |(key, item)| match fields.iter().find(|field| field.name == key) {
                        Some(field) => (key, widen(item, &field.r#type, defs)),
                        None => (key, item),
                    },
                )
                .collect(),
        ),
        // Extra items stay, so that the check of the value still sees its length.
        (Type::Tuple(types), Json::Array(items)) => Json::Array(
            (items.into_iter().enumerate())
                .map(|(index, item)| match types.get(index) {
                    Some(want) => widen(item, want, defs),
                    None => item,
                })
                .collect(),
        ),
        (_, value) => value,
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;

/// The nodes that a control tree tests.
fn tested(tree: &ControlPlan, found: &mut Vec<usize>) {
    match tree {
        ControlPlan::All(items) | ControlPlan::Any(items) => {
            items.iter().for_each(|item| tested(item, found));
        }
        ControlPlan::Not(inner) => tested(inner, found),
        ControlPlan::Test(node, _) => found.push(*node),
    }
}
