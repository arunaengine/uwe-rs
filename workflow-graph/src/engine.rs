//! Runs a driver against an executor and records the execution graph.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::attempts::Attempts;
use crate::executor::{Attempt, CancellationToken, Executor};
use crate::pending::{End, Pending, Slot, Take};
use crate::queue::Queue;
use crate::recorder::Recorder;
use crate::{
    Driver, DriverError, Event, ExecutionGraph, Files, Note, Observer, Outcome, Reuse, RunOptions,
    Task, TaskId,
};

#[derive(Debug, thiserror::Error)]
pub enum ExecuteError {
    #[error(transparent)]
    Driver(#[from] DriverError),
    #[error("task {task}: {message}")]
    Executor { task: String, message: String },
    /// The executor cannot run the task yet, like a local executor given a remote input.
    #[error("task {task}: {message}")]
    Unsupported { task: String, message: String },
    #[error("task id {0} was asked for twice")]
    DuplicateTask(TaskId),
    /// A task is to run after a task that the driver did not ask for before it.
    #[error("task {task} is to run after task {after}, which the driver did not ask for before it")]
    UnknownAfter { task: TaskId, after: TaskId },
    /// The machine failed, not the task: the container engine, the TES server or the cluster.
    /// The engine runs the task again, a few times.
    #[error("task {task}: {message}")]
    Machine { task: String, message: String },
    /// The task ran out of memory with less than it asks for, as earlier runs used less. The
    /// engine runs it once more with what it asks for, and counts that as no retry.
    #[error("task {task}: it ran out of the memory that earlier runs used")]
    Memory { task: String, outcome: Box<Outcome> },
    /// The run was stopped, like with Ctrl-C.
    #[error("the run was stopped")]
    Cancelled,
    /// A result could not be delivered to where the language expects it.
    #[error("cannot deliver {location} to {target}: {message}")]
    Delivery {
        location: String,
        target: String,
        message: String,
    },
}

impl ExecuteError {
    pub fn unsupported(&self) -> bool {
        match self {
            ExecuteError::Driver(error) => error.unsupported,
            ExecuteError::Unsupported { .. } => true,
            _ => false,
        }
    }

    /// Whether the machine or its memory limit failed the task, so that another attempt may work.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            ExecuteError::Machine { .. } | ExecuteError::Memory { .. }
        )
    }
}

/// The graph of a run, and why it stopped early if it did.
#[derive(Debug)]
pub struct Execution {
    pub graph: ExecutionGraph,
    pub error: Option<ExecuteError>,
    pub failure_hook_error: Option<DriverError>,
}

impl Execution {
    /// The graph of a run that succeeded, else the error.
    pub fn into_result(self) -> Result<ExecutionGraph, ExecuteError> {
        match self.error {
            None => Ok(self.graph),
            Some(error) => Err(error),
        }
    }
}

/// Runs the driver to its end, one task at a time in the order they were asked for, and
/// returns the graph of what ran. A task starts only when the tasks in its `after` list have
/// finished. On an error the graph so far is kept, so that a failed run can still be shown.
pub fn execute(workflow: &str, driver: &mut dyn Driver, executor: &mut dyn Executor) -> Execution {
    Engine::new(executor).run(workflow, driver)
}

/// Runs the driver to its end like [`execute`], with up to `max_pending` tasks pending at once
/// that finish in the given order.
pub fn execute_with(
    workflow: &str,
    driver: &mut dyn Driver,
    executor: &mut dyn Executor,
    options: &RunOptions,
) -> Execution {
    Engine::new(executor)
        .options(*options)
        .run(workflow, driver)
}

/// How often the engine runs a task again after the machine failed, by default.
const MACHINE_RETRIES: u32 = 2;

/// A run of a driver against an executor, with its options and an observer that hears what
/// happens, like the run database.
pub struct Engine<'a> {
    executor: &'a mut dyn Executor,
    options: RunOptions,
    observer: Option<&'a mut dyn Observer>,
    cancel: CancellationToken,
    retries: u32,
    retry_delay: Duration,
    no_cache_steps: Vec<String>,
    /// The number of attempts of each task so far.
    attempts: HashMap<TaskId, u32>,
    /// The attempt of a task that ended with [`ExecuteError::Memory`].
    starved: HashMap<TaskId, u32>,
    task_cancel: HashMap<TaskId, CancellationToken>,
}

impl<'a> Engine<'a> {
    /// A run with the default options, no observer, and two retries after failures of the
    /// machine.
    pub fn new(executor: &'a mut dyn Executor) -> Self {
        Engine {
            executor,
            options: RunOptions::default(),
            observer: None,
            cancel: CancellationToken::new(),
            retries: MACHINE_RETRIES,
            retry_delay: Duration::from_secs(1),
            no_cache_steps: Vec::new(),
            attempts: HashMap::new(),
            starved: HashMap::new(),
            task_cancel: HashMap::new(),
        }
    }

    pub fn options(mut self, options: RunOptions) -> Self {
        self.options = options;
        self
    }

    pub fn observer(mut self, observer: &'a mut dyn Observer) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Stops the run when the token fires, like on Ctrl-C: the attempts in flight stop, and the
    /// run ends with [`ExecuteError::Cancelled`].
    pub fn cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// How often a task runs again after the machine failed.
    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// The base pause for machine retries, doubled per attempt and capped at one minute.
    pub fn retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// Steps whose tasks neither read nor write cached results, like Nextflow's `cache false`.
    /// A name matches a step by its full name or by the last part of a nested name.
    pub fn no_cache_steps(mut self, steps: Vec<String>) -> Self {
        self.no_cache_steps = steps;
        self
    }

    /// Runs the driver to its end and returns the graph of what ran, and the error that
    /// stopped the run if there is one. On an error, the attempts in flight stop and the engine
    /// waits for their cleanup to complete. The observer hears the end of every run.
    pub fn run(mut self, workflow: &str, driver: &mut dyn Driver) -> Execution {
        let mut recorder = Recorder::new(workflow, driver.language());
        let result = Attempts::new(self.cancel.clone()).and_then(|mut attempts| {
            let mut pending = Pending::new(self.options.order);
            let result = self.drive(driver, &mut recorder, &mut pending, &mut attempts);
            if result.is_err() {
                self.stop(&mut recorder, &mut pending, &mut attempts);
            }
            result
        });
        // The daemons that still run stop with the run, which waits until they did.
        for cancel in self.task_cancel.values() {
            cancel.cancel();
        }
        if let Ok(runtime) = crate::runtime() {
            runtime.block_on(self.executor.release());
        }
        let error = result.err();
        let failure_hook_error = error.as_ref().and_then(|error| {
            let hook = driver.failed(error).err();
            let files = self.executor.files();
            let delivery = self
                .deliver_pending(driver, files.as_deref(), true)
                .err()
                .map(|error| DriverError::new(error.to_string()));
            match (hook, delivery) {
                (Some(hook), Some(delivery)) => Some(DriverError::new(format!(
                    "{}; failure report delivery: {}",
                    hook.message, delivery.message
                ))),
                (hook, delivery) => hook.or(delivery),
            }
        });
        self.report(Event::Ended {
            error: error.as_ref(),
        });
        Execution {
            graph: recorder.graph,
            error,
            failure_hook_error,
        }
    }

    fn report(&mut self, event: Event<'_>) {
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.event(event);
        }
    }

    /// The number of an attempt as retries count it, without the one that got too little memory.
    fn counted(&self, task: TaskId, attempt: u32) -> u32 {
        attempt - u32::from(self.starved.contains_key(&task))
    }

    fn check_cancel(&self) -> Result<(), ExecuteError> {
        if self.cancel.is_cancelled() {
            Err(ExecuteError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Records a task that the driver asked for and queues it.
    fn request(
        &mut self,
        mut task: Task,
        recorder: &mut Recorder,
        queue: &mut Queue,
        completed: Option<TaskId>,
    ) -> Result<(), ExecuteError> {
        // Only the reuse changes, which no cache key covers, and it only gets stricter.
        if (self.no_cache_steps.iter()).any(|name| names_step(name, &task.step)) {
            task.reuse = Reuse::Disabled;
        }
        let edges = recorder.add(&task, completed)?;
        self.task_cancel
            .entry(task.id)
            .or_insert_with(|| self.cancel.child_token());
        self.report(Event::Requested { task: &task, edges });
        queue.push(task);
        Ok(())
    }

    /// Records and queues the tasks that one call of the driver asked for, then the notes of
    /// that call, which may name those tasks. The notes count also when the call failed, as
    /// the failure may come from what the driver read.
    fn asked(
        &mut self,
        asked: Result<Vec<Task>, DriverError>,
        notes: Vec<Note>,
        recorder: &mut Recorder,
        queue: &mut Queue,
        completed: Option<TaskId>,
    ) -> Result<(), ExecuteError> {
        let first = recorder.graph.nodes.len();
        let result = asked.map_err(ExecuteError::from).and_then(|tasks| {
            (tasks.into_iter()).try_for_each(|task| self.request(task, recorder, queue, completed))
        });
        for (task, marker) in recorder.note(notes, first) {
            self.report(Event::Marked {
                task,
                marker: &marker,
            });
        }
        result
    }

    /// Starts the tasks that can start, up to the limit, then hands one outcome to the driver
    /// and queues the tasks it asks for, until no task is left.
    fn drive(
        &mut self,
        driver: &mut dyn Driver,
        recorder: &mut Recorder,
        pending: &mut Pending,
        attempts: &mut Attempts,
    ) -> Result<(), ExecuteError> {
        self.check_cancel()?;
        driver.use_cancel(self.cancel.clone());
        let mut queue = Queue::default();
        let mut retries: BTreeMap<(Instant, TaskId), Arc<Task>> = BTreeMap::new();
        let files = self.executor.files();
        if let Some(files) = &files {
            driver.use_files(files.clone());
        }
        let first = driver.start();
        let notes = driver.notes();
        self.asked(first, notes, recorder, &mut queue, None)?;
        self.deliver(driver, files.as_deref())?;
        let mut draining = false;
        loop {
            self.check_cancel()?;
            if driver.wake_at().is_some_and(|time| time <= Instant::now()) {
                let next = driver.wake();
                let notes = driver.notes();
                self.asked(next, notes, recorder, &mut queue, None)?;
                self.deliver(driver, files.as_deref())?;
            }
            for task in driver.cancellations() {
                if let Some(cancel) = self.task_cancel.get(&task) {
                    cancel.cancel();
                }
            }
            // After a failure that ends the run once the running tasks have ended, no task
            // starts: not one of the queue, a planned retry or one that waits in the executor.
            if !draining && driver.draining() {
                draining = true;
                queue.clear();
                retries.clear();
                self.executor.hold();
            }
            while !draining
                && pending.len() < self.options.max_pending.max(1)
                && retries
                    .first_key_value()
                    .is_some_and(|(&(time, _), _)| time <= Instant::now())
            {
                let (_, task) = retries.pop_first().unwrap();
                driver.prepare_retry(task.id)?;
                self.start(task, driver, pending, attempts)?;
            }
            while !draining
                && pending.len() < self.options.max_pending.max(1)
                && let Some(task) = queue.next()
            {
                self.start(Arc::new(task), driver, pending, attempts)?;
            }
            self.check_cancel()?;
            let slot = match pending.take() {
                Take::Empty | Take::Wait => {
                    let retry = (pending.len() < self.options.max_pending.max(1))
                        .then(|| retries.first_key_value().map(|(&(time, _), _)| time))
                        .flatten();
                    let deadline = driver.wake_at().into_iter().chain(retry).min();
                    let ended = match deadline {
                        Some(deadline) => attempts.next_wake(deadline)?,
                        None if pending.len() == 0 => break,
                        None => Some(attempts.next()?),
                    };
                    let Some(ended) = ended else { continue };
                    pending.end(ended.id, ended.attempt, ended.result);
                    continue;
                }
                Take::Ended(slot) => slot,
            };
            let Slot {
                task,
                attempt,
                started,
                end,
            } = *slot;
            let Some(End { result, time, .. }) = end else {
                continue;
            };
            let mut outcome = match result {
                Ok(outcome) => outcome,
                Err(error) if driver.handles_error(task.id, &error) => {
                    failed(&task, &error, attempt, started, time)
                }
                Err(error) => {
                    let outcome = failed(&task, &error, attempt, started, time);
                    let starved = matches!(error, ExecuteError::Memory { .. })
                        && self.starved.insert(task.id, attempt).is_none();
                    let counted = self.counted(task.id, attempt);
                    let retried =
                        !draining && (starved || error.retryable() && counted <= self.retries);
                    recorder.finished(&outcome);
                    self.report(Event::Finished {
                        outcome: &outcome,
                        attempt,
                        retried,
                    });
                    if retried {
                        let pause = retry_pause(self.retry_delay, attempt);
                        tracing::debug!(task = %task.name, attempt, delay_ms = pause.as_millis(), "waiting to retry after a machine failure");
                        retries.insert((Instant::now() + pause, task.id), task);
                        continue;
                    }
                    if draining && (error.retryable() || matches!(error, ExecuteError::Cancelled)) {
                        continue;
                    }
                    return Err(error);
                }
            };
            outcome.id = task.id;
            outcome.attempt = attempt;
            outcome.accepted = None;
            outcome.started.get_or_insert(started);
            outcome.ended.get_or_insert(time);
            recorder.finished(&outcome);
            self.report(Event::Finished {
                outcome: &outcome,
                attempt,
                retried: false,
            });
            let id = outcome.id;
            // A daemon runs on after its outcome, until the driver or the end of the run stops it.
            let daemon = outcome.address.is_some();
            let counted = self.counted(id, attempt);
            outcome.attempt = counted;
            let next = driver.complete(outcome);
            let accepted = driver.take_acceptance(id, counted);
            recorder.validated(id, accepted);
            self.report(Event::Validated {
                task: id,
                attempt,
                accepted,
            });
            let settlement = self.executor.settle(id, attempt, accepted);
            crate::runtime()?.block_on(async {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => Err(ExecuteError::Cancelled),
                    result = settlement => result,
                }
            })?;
            let notes = driver.notes();
            // A driver that asks for the task again retries it; the tasks after it wait.
            let again = (next.as_ref()).is_ok_and(|next| next.iter().any(|task| task.id == id));
            self.asked(next, notes, recorder, &mut queue, Some(id))?;
            if !again {
                queue.finished(id);
                // A task that ended, or a daemon that failed, may still hold work that waits
                // for its token, like the container of a daemon that was never ready.
                if !daemon && let Some(cancel) = self.task_cancel.remove(&id) {
                    cancel.cancel();
                }
            }
            self.deliver(driver, files.as_deref())?;
        }
        driver.finish()?;
        self.deliver(driver, files.as_deref())
    }

    /// Delivers the files that the driver asks for, when the executor has real files.
    fn deliver(
        &mut self,
        driver: &mut dyn Driver,
        files: Option<&dyn Files>,
    ) -> Result<(), ExecuteError> {
        self.deliver_pending(driver, files, false)
    }

    fn deliver_pending(
        &mut self,
        driver: &mut dyn Driver,
        files: Option<&dyn Files>,
        finalizing: bool,
    ) -> Result<(), ExecuteError> {
        if !finalizing {
            self.check_cancel()?;
        }
        for delivery in driver.deliveries() {
            if !finalizing {
                self.check_cancel()?;
            }
            self.report(Event::Delivered {
                delivery: &delivery,
            });
            if let Some(files) = files {
                files
                    .deliver(&delivery)
                    .map_err(|error| ExecuteError::Delivery {
                        location: delivery.location.clone(),
                        target: delivery.target.clone(),
                        message: error.to_string(),
                    })?;
                driver.delivered(&delivery)?;
            }
        }
        if finalizing {
            Ok(())
        } else {
            self.check_cancel()
        }
    }

    /// Starts the next attempt of a task.
    fn start(
        &mut self,
        task: Arc<Task>,
        driver: &mut dyn Driver,
        pending: &mut Pending,
        attempts: &mut Attempts,
    ) -> Result<(), ExecuteError> {
        self.check_cancel()?;
        let number = self.attempts.entry(task.id).or_insert(0);
        *number += 1;
        let number = *number;
        self.report(Event::Started {
            task: task.id,
            attempt: number,
        });
        pending.start(task.clone(), number);
        let attempt = Attempt {
            task: task.clone(),
            number,
            cancel: self.task_cancel[&task.id].clone(),
        };
        let cancelled = attempt.cancel.is_cancelled();
        let running = if cancelled {
            crate::Running::ended(Err(ExecuteError::Cancelled))
        } else {
            self.executor.run(attempt)
        };
        let ended = attempts.start(task.id, number, running);
        // On resume the executor answers from the cache at once, and the task does not start.
        let cached = (ended.as_ref())
            .is_some_and(|ended| matches!(&ended.result, Ok(outcome) if outcome.cached));
        // The driver heard of the start that this attempt repeats.
        let repeated = self.starved.get(&task.id) == Some(&(number - 1));
        if !cancelled && !cached && !repeated {
            driver.started(task.id, self.counted(task.id, number));
        }
        if let Some(ended) = ended {
            pending.end(ended.id, ended.attempt, ended.result);
        }
        Ok(())
    }

    /// Stops the attempts in flight and waits for them to end. The observer hears how
    /// each one ended; the driver does not.
    fn stop(&mut self, recorder: &mut Recorder, pending: &mut Pending, attempts: &mut Attempts) {
        attempts.cancel.cancel();
        while pending.running()
            && let Some(ended) = attempts.next_stopped()
        {
            pending.end(ended.id, ended.attempt, ended.result);
        }
        while let Take::Ended(slot) = pending.take_any() {
            let Some(end) = &slot.end else { continue };
            let mut outcome = match &end.result {
                Ok(outcome) => outcome.clone(),
                Err(error) => failed(&slot.task, error, slot.attempt, slot.started, end.time),
            };
            outcome.id = slot.task.id;
            outcome.attempt = slot.attempt;
            outcome.accepted = None;
            outcome.started.get_or_insert(slot.started);
            outcome.ended.get_or_insert(end.time);
            recorder.finished(&outcome);
            self.report(Event::Finished {
                outcome: &outcome,
                attempt: slot.attempt,
                retried: false,
            });
        }
    }
}

/// Whether `name` is the full name of `step` or the last part of it, like `FASTQC` for the
/// Nextflow process `NFCORE:DEMO:FASTQC` or `sort` for the CWL step `align/sort`.
fn names_step(name: &str, step: &str) -> bool {
    name == step || step.rsplit([':', '/']).next() == Some(name)
}

fn retry_pause(base: Duration, attempt: u32) -> Duration {
    let ceiling = base
        .saturating_mul(2_u32.saturating_pow(attempt.saturating_sub(1)))
        .min(Duration::from_secs(60));
    let random = std::collections::hash_map::RandomState::new().hash_one(attempt);
    ceiling.mul_f64(0.5 + (random as f64 / u64::MAX as f64) * 0.5)
}

/// The outcome of an attempt that failed without one, for the observer: exit code -1 and the
/// error as its standard error.
fn failed(
    task: &Task,
    error: &ExecuteError,
    attempt: u32,
    started: SystemTime,
    ended: SystemTime,
) -> Outcome {
    if let ExecuteError::Memory { outcome, .. } = error {
        return Outcome {
            // The tool may have ended well without a part of its work, which is no success.
            exit_code: match outcome.exit_code {
                0 => 137,
                code => code,
            },
            started: outcome.started.or(Some(started)),
            ended: outcome.ended.or(Some(ended)),
            ..Outcome::clone(outcome)
        };
    }
    Outcome {
        id: task.id,
        attempt,
        exit_code: -1,
        error: Some(match error {
            ExecuteError::Machine { .. } => crate::TaskError::Transient,
            ExecuteError::Cancelled => crate::TaskError::Cancelled,
            _ => crate::TaskError::System,
        }),
        stderr: error.to_string(),
        started: Some(started),
        ended: Some(ended),
        ..Outcome::default()
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn bounds_retry_jitter() {
        for attempt in 1..=8 {
            let ceiling = Duration::from_secs((1_u64 << (attempt - 1)).min(60));
            let pause = retry_pause(Duration::from_secs(1), attempt);
            assert!(pause >= ceiling / 2 && pause <= ceiling);
        }
        assert!(retry_pause(Duration::MAX, u32::MAX) <= Duration::from_secs(60));
    }
}
