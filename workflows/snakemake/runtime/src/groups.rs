//! Finds connected group jobs and combines their ordered commands in one container task.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use python_evaluator::{Interpreter, Key, Value};
use workflow_graph::{Reuse, Task, TaskId};

use crate::functions::{call_input_function, is_callable};
use crate::objects::NamedList;
use crate::plan::Planner;
use crate::shell::quote;

/// The group jobs of the needed jobs, by the `group:` of their rules or the `groups` of the
/// profile, as connected parts that `group-components` may join.
pub fn components(
    interpreter: &mut Interpreter,
    planner: &Planner,
    order: &[usize],
    needed: &HashMap<usize, bool>,
    fixed: &HashMap<usize, TaskId>,
    profile: &crate::profile::Profile,
) -> Result<HashMap<usize, Rc<Vec<usize>>>, python_evaluator::Error> {
    let mut labels = HashMap::new();
    for job in order {
        let entry = &planner.jobs[*job];
        let rule = &planner.rules[entry.rule];
        // A `cwl:` job runs its CWL run as tasks of their own, outside the group job; the
        // jobs of the group around it form group jobs of their own.
        if !needed.get(job).copied().unwrap_or(false)
            || rule.localrule
            || rule.checkpoint
            || matches!(rule.action, crate::rule::Action::Cwl(_))
            || entry.incomplete
            || fixed.contains_key(job)
        {
            continue;
        }
        // The `groups` of a profile replace those of the rules, as Snakemake's `Rule.group`.
        let assigned = (profile.groups.iter().rev())
            .find(|(name, _)| *name == rule.name)
            .map(|(_, group)| Value::str(group.as_str()));
        if let Some(group) = &assigned.or_else(|| rule.group.clone()) {
            let callable = is_callable(interpreter, group);
            let value = if callable {
                call_input_function(
                    interpreter,
                    group,
                    &NamedList::wildcards(&entry.wildcards),
                    &[],
                )?
            } else {
                group.clone()
            };
            let value = if !callable && let Some(label) = value.as_str() {
                Value::str(
                    crate::pattern::apply(label, &entry.wildcards)
                        .map_err(crate::workflow::workflow_error)?,
                )
            } else {
                value
            };
            if !value.is_none() {
                labels.insert(*job, Key::new(value)?);
            }
        }
    }
    let mut neighbors: HashMap<usize, Vec<usize>> = HashMap::new();
    for job in order {
        for (_, producer) in &planner.jobs[*job].dependencies {
            if labels.contains_key(job) && labels.get(job) == labels.get(producer) {
                neighbors.entry(*job).or_default().push(*producer);
                neighbors.entry(*producer).or_default().push(*job);
            }
        }
    }
    let mut result = HashMap::new();
    for job in order {
        if !labels.contains_key(job) {
            continue;
        }
        if result.contains_key(job) {
            continue;
        }
        let mut members = HashSet::new();
        let mut pending = vec![*job];
        while let Some(member) = pending.pop() {
            if !members.insert(member) {
                continue;
            }
            pending.extend(neighbors.get(&member).into_iter().flatten().copied());
        }
        let ordered: Vec<usize> = order
            .iter()
            .copied()
            .filter(|job| members.contains(job))
            .collect();
        if ordered
            .iter()
            .any(|job| !crate::services::service_files(&planner.jobs[*job]).is_empty())
        {
            for member in ordered {
                result.insert(member, Rc::new(vec![member]));
            }
            continue;
        }
        let mut external = Vec::new();
        let ordered = Rc::new(ordered);
        for member in ordered.iter() {
            external.extend(
                planner.jobs[*member]
                    .dependencies
                    .iter()
                    .map(|(_, job)| *job)
                    .filter(|job| !members.contains(job)),
            );
        }
        let mut seen = HashSet::new();
        while let Some(job) = external.pop() {
            if members.contains(&job) {
                return Err(crate::workflow::workflow_error(
                    "Error in group: dependencies leave and re-enter the component through jobs outside the group",
                ));
            }
            if seen.insert(job) {
                external.extend(planner.jobs[job].dependencies.iter().map(|(_, job)| *job));
            }
        }
        for member in ordered.iter() {
            result.insert(*member, ordered.clone());
        }
    }
    join(order, &labels, &mut result, profile)?;
    // A benchmark file is written by the driver only after the task of its job ends, so a job
    // that reads it cannot share that task without seeing an earlier run's file or none.
    let components: Vec<Rc<Vec<usize>>> = order
        .iter()
        .filter_map(|job| result.get(job).filter(|part| part.first() == Some(job)))
        .cloned()
        .collect();
    for component in components {
        if has_benchmark_edge(planner, &component) {
            for member in component.iter() {
                result.insert(*member, Rc::new(vec![*member]));
            }
        }
    }
    Ok(result)
}

fn has_benchmark_edge(planner: &Planner, members: &[usize]) -> bool {
    members.iter().any(|consumer| {
        planner.jobs[*consumer]
            .dependencies
            .iter()
            .any(|(file, producer)| {
                members.contains(producer)
                    && planner.jobs[*producer]
                        .benchmark
                        .as_ref()
                        .and_then(Value::as_str)
                        == Some(file.as_str())
            })
    })
}

/// Joins the connected parts of each group of `group-components`, that many parts at a time
/// in the order of the jobs, as Snakemake's `_update_group_components`.
fn join(
    order: &[usize],
    labels: &HashMap<usize, Key>,
    result: &mut HashMap<usize, Rc<Vec<usize>>>,
    profile: &crate::profile::Profile,
) -> Result<(), python_evaluator::Error> {
    for (group, count) in &profile.group_components {
        let label = Key::new(Value::str(group.as_str()))?;
        let parts: Vec<Rc<Vec<usize>>> = (order.iter())
            .filter(|job| labels.get(job) == Some(&label))
            .filter_map(|job| result.get(job).filter(|part| part.first() == Some(job)))
            .cloned()
            .collect();
        for chunk in parts.chunks((*count).max(1)) {
            let members: HashSet<usize> =
                chunk.iter().flat_map(|part| part.iter()).copied().collect();
            let joined: Rc<Vec<usize>> = Rc::new(
                order
                    .iter()
                    .copied()
                    .filter(|job| members.contains(job))
                    .collect(),
            );
            for member in joined.iter() {
                result.insert(*member, joined.clone());
            }
        }
    }
    Ok(())
}

/// The layer of each job of a group: one more than the latest job of the group it waits for.
pub fn layers(planner: &Planner, jobs: &[usize]) -> Vec<usize> {
    let mut layers: Vec<usize> = Vec::with_capacity(jobs.len());
    for job in jobs {
        let layer = (jobs.iter().zip(&layers))
            .filter(|(other, _)| {
                (planner.jobs[*job].dependencies.iter()).any(|(_, producer)| producer == *other)
            })
            .map(|(_, layer)| layer + 1)
            .max()
            .unwrap_or(0);
        layers.push(layer);
    }
    layers
}

/// Snakemake's `UUID_NAMESPACE`: `uuid5(NAMESPACE_URL, "https://snakemake.readthedocs.io")`.
const UUID_NAMESPACE: [u8; 16] = [
    0x44, 0x59, 0x2e, 0x7e, 0x67, 0x32, 0x57, 0x53, 0x92, 0x25, 0xca, 0x7e, 0x17, 0x21, 0x6e, 0x3c,
];

/// The id of a group job, as Snakemake's `GroupJob.jobid`: the UUID5 of the last job of its
/// final layer, which stays stable when upstream `groupid` inputs join the group.
pub fn group_jobid(planner: &Planner, members: &[usize]) -> String {
    let depths = layers(planner, members);
    let deepest = depths.iter().copied().max().unwrap_or(0);
    let mut last: Vec<usize> = members
        .iter()
        .copied()
        .zip(depths)
        .filter_map(|(job, depth)| (depth == deepest).then_some(job))
        .collect();
    last.sort_by(|a, b| {
        planner
            .compare(planner.jobs[*a].rule, planner.jobs[*b].rule)
            .cmp(&0)
    });
    let chosen = last.last().copied().unwrap_or(members[0]);
    let entry = &planner.jobs[chosen];
    let mut pairs: Vec<String> = entry
        .wildcards
        .iter()
        .map(|(name, value)| format!("{name}:{value}"))
        .collect();
    pairs.sort();
    let name = format!("{}:{}", planner.rules[entry.rule].name, pairs.join(","));
    uuid5(&UUID_NAMESPACE, &name)
}

fn uuid5(namespace: &[u8; 16], name: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(namespace);
    hasher.update(name.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hasher.finalize()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn combine(
    members: &[Task],
    id: TaskId,
    pipes: &[String],
    services: &[String],
    prior: &[Vec<String>],
) -> Result<Task, String> {
    let mut members = members.to_vec();
    let mut conflicts = HashSet::new();
    let mut staged = HashMap::new();
    for task in &members {
        for input in &task.inputs {
            if input.path.starts_with(crate::embedded::SCRIPTS_FOLDER)
                && let Some(known) = staged.insert(input.path.clone(), input.clone())
                && known != *input
            {
                conflicts.insert(input.path.clone());
            }
        }
    }
    for (number, task) in members.iter_mut().enumerate() {
        for input in &mut task.inputs {
            if conflicts.contains(&input.path) {
                let old = input.path.clone();
                let tail = old.strip_prefix(crate::embedded::SCRIPTS_FOLDER).unwrap();
                input.path = format!("{}/{number}{tail}", crate::embedded::SCRIPTS_FOLDER);
                for argument in &mut task.command {
                    *argument = argument.replace(&old, &input.path);
                }
            }
        }
    }
    let transient: Vec<_> = pipes.iter().chain(services).cloned().collect();
    let mut group = crate::services::combine(&members, &transient, id)?;
    group.inputs.retain(|input| {
        !members.iter().any(|member| {
            member.outputs.iter().any(|output| {
                output.ends_with('/')
                    && std::path::Path::new(&input.path).starts_with(output.trim_end_matches('/'))
            })
        })
    });
    for task in &members {
        for input in &task.inputs {
            if let Some(staged) = group.inputs.iter().find(|staged| staged.path == input.path)
                && staged != input
            {
                return Err(format!(
                    "Group jobs require different contents at staged input {}",
                    input.path
                ));
            }
        }
    }
    let mut script = String::new();
    let mut duration = Some(0_u64);
    group.resources = Default::default();
    for task in &members {
        let exports: String = task
            .environment
            .iter()
            .map(|(name, value)| format!("export {name}={}; ", quote(value)))
            .collect();
        let command = task
            .command
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        if !command.is_empty() {
            script.push_str(&format!("( {exports}exec {command} ) || exit $?\n"));
        }
        let own = &task.resources;
        group.resources.cpus = Some(
            group
                .resources
                .cpus
                .unwrap_or(1.0)
                .max(own.cpus.unwrap_or(1.0)),
        );
        group.resources.memory_bytes = group.resources.memory_bytes.max(own.memory_bytes);
        group.resources.disk_bytes = group.resources.disk_bytes.max(own.disk_bytes);
        group.resources.gpus = group.resources.gpus.max(own.gpus);
        duration = duration
            .zip(own.time_seconds)
            .map(|(sum, time)| sum.saturating_add(time));
        group.reuse = stricter_reuse(group.reuse, task.reuse);
    }
    group.resources.time_seconds = duration;
    // Snakemake runs the jobs of a group at once as far as their files allow, and jobs of a
    // group may share files they do not declare (test_group_parallel).
    let parallel = members.len() > 1;
    if !pipes.is_empty() {
        group.resources = crate::services::resources(&members);
    } else if parallel {
        layered(&members, &mut group.resources);
    }
    if parallel {
        script = crate::pipes::script(&members, pipes, services, prior);
    }
    group.command = vec![
        if parallel { "bash" } else { "sh" }.into(),
        "-c".into(),
        script.clone(),
    ];
    group.script = Some(script);
    Ok(group)
}

/// The cores and memory of a group whose jobs run at once when their inputs are ready: the
/// most that the jobs of one layer of the group need together.
fn layered(members: &[Task], resources: &mut workflow_graph::Resources) {
    let mut layers: Vec<usize> = Vec::with_capacity(members.len());
    for task in members {
        let layer = (members.iter().zip(&layers))
            .filter(|(producer, _)| crate::services::depends_on(task, producer))
            .map(|(_, layer)| layer + 1)
            .max()
            .unwrap_or(0);
        layers.push(layer);
    }
    let mut cpus: HashMap<usize, f64> = HashMap::new();
    let mut memory: HashMap<usize, u64> = HashMap::new();
    for (task, layer) in members.iter().zip(&layers) {
        *cpus.entry(*layer).or_default() += task.resources.cpus.unwrap_or(1.0);
        if let Some(bytes) = task.resources.memory_bytes {
            *memory.entry(*layer).or_default() += bytes;
        }
    }
    resources.cpus = cpus.into_values().reduce(f64::max);
    resources.memory_bytes = memory.into_values().max();
}

/// The stricter of two cache reuse policies: `Disabled` overrides `Denied`, `Lineage` and
/// `Allowed`.
pub(crate) fn stricter_reuse(first: Reuse, second: Reuse) -> Reuse {
    let rank = |reuse| match reuse {
        Reuse::Allowed => 0,
        Reuse::Lineage => 1,
        Reuse::Denied => 2,
        Reuse::Disabled => 3,
    };
    if rank(second) > rank(first) {
        second
    } else {
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(step: &str, reuse: Reuse) -> Task {
        Task {
            step: step.into(),
            name: step.into(),
            command: vec!["true".into()],
            reuse,
            ..Task::default()
        }
    }

    #[test]
    fn keeps_strictest_reuse() {
        for (first, second, expected) in [
            (Reuse::Disabled, Reuse::Denied, Reuse::Disabled),
            (Reuse::Disabled, Reuse::Lineage, Reuse::Disabled),
            (Reuse::Denied, Reuse::Lineage, Reuse::Denied),
            (Reuse::Lineage, Reuse::Denied, Reuse::Denied),
            (Reuse::Allowed, Reuse::Lineage, Reuse::Lineage),
            (Reuse::Allowed, Reuse::Allowed, Reuse::Allowed),
        ] {
            let members = [member("a", first), member("b", second)];
            let combined = combine(&members, TaskId(1), &[], &[], &[]).unwrap();
            assert_eq!(combined.reuse, expected, "{first:?} + {second:?}");
        }
    }
}
