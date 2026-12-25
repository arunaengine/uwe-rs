//! Checks concurrent attempts, retries, dependency gates and cancellation through the engine.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use workflow_graph::{
    Attempt, CancellationToken, Driver, DriverError, Engine, Event, ExecuteError, Executor,
    Language, Observer, Order, Outcome, RunOptions, Running, Task, TaskId,
};

/// Asks for fixed tasks at the start, notes the outcomes it hears, and asks again for a task
/// whose exit code is not 0 until it has heard it `retries` times.
#[derive(Default)]
struct Tasks {
    first: Vec<Task>,
    retries: u32,
    heard: Vec<(TaskId, u32, i32)>,
    started: Vec<(TaskId, u32)>,
    cancel_on_finish: Option<CancellationToken>,
    retry_success: Option<TaskId>,
}

impl Driver for Tasks {
    fn language(&self) -> Language {
        Language::Snakemake
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        Ok(std::mem::take(&mut self.first))
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        self.heard
            .push((outcome.id, outcome.attempt, outcome.exit_code));
        if (outcome.exit_code != 0 || self.retry_success == Some(outcome.id))
            && outcome.attempt <= self.retries
        {
            return Ok(vec![task(outcome.id.0, &[])]);
        }
        Ok(Vec::new())
    }

    fn started(&mut self, task: TaskId, attempt: u32) {
        self.started.push((task, attempt));
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        if let Some(cancel) = &self.cancel_on_finish {
            cancel.cancel();
        }
        Ok(())
    }
}

fn task(id: u64, after: &[u64]) -> Task {
    Task {
        id: TaskId(id),
        name: format!("t{id}"),
        command: vec!["true".into()],
        after: after.iter().copied().map(TaskId).collect(),
        ..Task::default()
    }
}

#[test]
fn planning_receives_cancellation() {
    #[derive(Default)]
    struct Planning {
        cancel: Option<CancellationToken>,
    }
    impl Driver for Planning {
        fn language(&self) -> Language {
            Language::Cwl
        }
        fn use_cancel(&mut self, cancel: CancellationToken) {
            self.cancel = Some(cancel);
        }
        fn start(&mut self) -> Result<Vec<Task>, DriverError> {
            self.cancel
                .as_ref()
                .expect("planning cancellation supplied")
                .cancel();
            Ok(vec![task(1, &[])])
        }
        fn complete(&mut self, _: Outcome) -> Result<Vec<Task>, DriverError> {
            Ok(Vec::new())
        }
        fn finish(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
    }
    let cancel = CancellationToken::new();
    let execution = Engine::new(&mut Sleeper::default())
        .cancel(cancel.clone())
        .run("planning", &mut Planning::default());
    assert!(cancel.is_cancelled());
    assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
}

/// Sleeps as long as each task says, in milliseconds by its id, and fails the attempts it is
/// told to: with the machine, with too little memory, or with an exit code.
#[derive(Default)]
struct Sleeper {
    sleep: HashMap<u64, u64>,
    machine_failures: HashMap<(u64, u32), ()>,
    memory_failures: HashMap<(u64, u32), ()>,
    exit_codes: HashMap<(u64, u32), i32>,
    /// Whether an attempt saw the run stop.
    cancelled: Arc<Mutex<Vec<TaskId>>>,
}

impl Executor for Sleeper {
    fn run(&mut self, attempt: Attempt) -> Running {
        let id = attempt.task.id;
        let key = (id.0, attempt.number);
        let sleep = Duration::from_millis(self.sleep.get(&id.0).copied().unwrap_or(0));
        let machine = self.machine_failures.contains_key(&key);
        let memory = self.memory_failures.contains_key(&key);
        let exit_code = self.exit_codes.get(&key).copied().unwrap_or(0);
        let cancelled = self.cancelled.clone();
        Running::new(async move {
            tokio::select! {
                () = tokio::time::sleep(sleep) => {}
                () = attempt.cancel.cancelled() => {
                    cancelled.lock().unwrap().push(id);
                    return Err(ExecuteError::Cancelled);
                }
            }
            if machine {
                return Err(ExecuteError::Machine {
                    task: attempt.task.name.clone(),
                    message: "the container engine went away".into(),
                });
            }
            let outcome = Outcome {
                id,
                exit_code,
                ..Outcome::default()
            };
            if memory {
                return Err(ExecuteError::Memory {
                    task: attempt.task.name.clone(),
                    outcome: Box::new(outcome),
                });
            }
            Ok(outcome)
        })
    }
}

/// Notes the attempts that ended and whether the engine ran them again.
#[derive(Default)]
struct Retries(Vec<(TaskId, u32, bool)>);

impl Observer for Retries {
    fn event(&mut self, event: Event<'_>) {
        if let Event::Finished {
            outcome,
            attempt,
            retried,
        } = event
        {
            self.0.push((outcome.id, attempt, retried));
        }
    }
}

fn options(max_pending: usize, order: Order) -> RunOptions {
    RunOptions { max_pending, order }
}

#[test]
fn orders_concurrent_attempts() {
    let mut driver = Tasks {
        first: (1..=4).map(|id| task(id, &[])).collect(),
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        sleep: HashMap::from([(1, 400), (2, 300), (3, 200), (4, 100)]),
        ..Sleeper::default()
    };
    let begin = Instant::now();
    let execution = Engine::new(&mut executor)
        .options(options(4, Order::Finished))
        .run("sleepers", &mut driver);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    // Four attempts of up to 400 ms that run at the same time take less than their sum.
    assert!(
        begin.elapsed() < Duration::from_millis(900),
        "{:?}",
        begin.elapsed()
    );
    let heard: Vec<u64> = driver.heard.iter().map(|(id, _, _)| id.0).collect();
    assert_eq!(heard, [4, 3, 2, 1]);
}

#[test]
fn orders_ignore_completion() {
    let mut driver = Tasks {
        first: (1..=3).map(|id| task(id, &[])).collect(),
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        sleep: HashMap::from([(1, 150), (2, 0), (3, 50)]),
        ..Sleeper::default()
    };
    Engine::new(&mut executor)
        .options(options(3, Order::AsAsked))
        .run("sleepers", &mut driver);
    let heard: Vec<u64> = driver.heard.iter().map(|(id, _, _)| id.0).collect();
    assert_eq!(heard, [1, 2, 3]);
}

#[test]
fn retries_machine_failures() {
    let mut driver = Tasks {
        first: vec![task(1, &[])],
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        machine_failures: HashMap::from([((1, 1), ())]),
        ..Sleeper::default()
    };
    let mut retries = Retries::default();
    let execution = Engine::new(&mut executor)
        .observer(&mut retries)
        .run("machine", &mut driver);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert_eq!(driver.heard, [(TaskId(1), 2, 0)]);
    assert_eq!(retries.0, [(TaskId(1), 1, true), (TaskId(1), 2, false)]);
    // Without retries left, the failure of the machine stops the run.
    let mut driver = Tasks {
        first: vec![task(1, &[])],
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        machine_failures: HashMap::from([((1, 1), ()), ((1, 2), ())]),
        ..Sleeper::default()
    };
    let execution = Engine::new(&mut executor)
        .observer(&mut retries)
        .retries(1)
        .run("machine", &mut driver);
    assert_eq!(execution.graph.nodes[0].exit_code, Some(-1));
    assert_eq!(
        retries.0[2..],
        [(TaskId(1), 1, true), (TaskId(1), 2, false)]
    );
    assert!(
        matches!(execution.error, Some(ExecuteError::Machine { .. })),
        "{:?}",
        execution.error
    );
}

#[test]
fn memory_keeps_retries() {
    // Task 1 then loses its machine and task 2 fails itself, with one retry for each.
    let mut driver = Tasks {
        first: vec![task(1, &[]), task(2, &[])],
        retries: 1,
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        machine_failures: HashMap::from([((1, 2), ())]),
        memory_failures: HashMap::from([((1, 1), ()), ((2, 1), ())]),
        exit_codes: HashMap::from([((1, 1), 137), ((2, 1), 137), ((2, 2), 3)]),
        ..Sleeper::default()
    };
    let mut retries = Retries::default();
    let execution = Engine::new(&mut executor)
        .observer(&mut retries)
        .retries(1)
        .retry_delay(Duration::ZERO)
        .run("memory", &mut driver);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let of = |id| retries.0.iter().filter(move |ended| ended.0 == TaskId(id));
    let again = |id| of(id).map(|ended| (ended.1, ended.2)).collect::<Vec<_>>();
    assert_eq!(again(1), [(1, true), (2, true), (3, false)]);
    assert_eq!(again(2), [(1, true), (2, false), (3, false)]);
    driver.heard.sort();
    assert_eq!(
        driver.heard,
        [(TaskId(1), 2, 0), (TaskId(2), 1, 3), (TaskId(2), 2, 0)]
    );
    // It hears once of each start that it counts, so an observer notes no task twice.
    driver.started.sort();
    assert_eq!(
        driver.started,
        [
            (TaskId(1), 1),
            (TaskId(1), 2),
            (TaskId(2), 1),
            (TaskId(2), 2)
        ]
    );
}

/// A task that lost a process to its memory limit but ended with exit code 0 gave no result,
/// so it must not count as a success when the run drains or stops before it runs again.
#[test]
fn starved_attempts_fail() {
    struct Starved(CancellationToken);
    impl Executor for Starved {
        fn run(&mut self, attempt: Attempt) -> Running {
            let id = attempt.task.id;
            if id == TaskId(1) {
                return Running::ended(Ok(Outcome {
                    id,
                    exit_code: 1,
                    ..Outcome::default()
                }));
            }
            self.0.cancel();
            Running::ended(Err(ExecuteError::Memory {
                task: attempt.task.name.clone(),
                outcome: Box::new(Outcome {
                    id,
                    ..Outcome::default()
                }),
            }))
        }
    }
    for stops in [false, true] {
        let mut driver = Draining {
            first: vec![task(1, &[]), task(2, &[])],
            ..Draining::default()
        };
        let token = CancellationToken::new();
        let mut executor = Starved(match stops {
            true => token.clone(),
            false => CancellationToken::new(),
        });
        let mut finished = Retries::default();
        let execution = Engine::new(&mut executor)
            .options(options(2, Order::AsAsked))
            .cancel(token)
            .observer(&mut finished)
            .run("starved", &mut driver);
        assert!(execution.error.is_some(), "stops {stops}");
        assert!(finished.0.contains(&(TaskId(2), 1, false)), "stops {stops}");
        assert_eq!(
            execution.graph.nodes[1].exit_code,
            Some(137),
            "stops {stops}"
        );
    }
}

#[test]
fn cancels_retry_backoff() {
    /// Starts a delayed cancel when an attempt ends so the cancel meets the retry wait.
    struct Stops(
        CancellationToken,
        Retries,
        Option<std::thread::JoinHandle<()>>,
    );

    impl Observer for Stops {
        fn event(&mut self, event: Event<'_>) {
            let ended = matches!(event, Event::Finished { .. });
            self.1.event(event);
            if ended && self.2.is_none() {
                let token = self.0.clone();
                self.2 = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(20));
                    token.cancel();
                }));
            }
        }
    }

    let token = CancellationToken::new();
    let mut driver = Tasks {
        first: vec![task(1, &[])],
        ..Default::default()
    };
    let mut executor = Sleeper {
        machine_failures: HashMap::from([((1, 1), ())]),
        ..Default::default()
    };
    let mut stops = Stops(token.clone(), Retries::default(), None);
    let started = std::time::Instant::now();
    let execution = Engine::new(&mut executor)
        .observer(&mut stops)
        .cancel(token)
        .retry_delay(Duration::from_secs(60))
        .run("backoff", &mut driver);
    if let Some(handle) = stops.2.take() {
        let _ = handle.join();
    }
    assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(stops.1.0, [(TaskId(1), 1, true)]);
}

#[test]
fn backoff_allows_progress() {
    struct Progress {
        cancel: CancellationToken,
        deadline: Option<Instant>,
        heard: Vec<TaskId>,
        woke: bool,
    }
    impl Driver for Progress {
        fn language(&self) -> Language {
            Language::Cwl
        }
        fn start(&mut self) -> Result<Vec<Task>, DriverError> {
            Ok(vec![task(1, &[]), task(2, &[])])
        }
        fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
            self.heard.push(outcome.id);
            self.deadline = Some(Instant::now());
            Ok(Vec::new())
        }
        fn wake_at(&self) -> Option<Instant> {
            self.deadline
        }
        fn wake(&mut self) -> Result<Vec<Task>, DriverError> {
            self.woke = true;
            self.deadline = None;
            self.cancel.cancel();
            Ok(Vec::new())
        }
        fn finish(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
    }
    struct FailFirst(Vec<(TaskId, u32)>);
    impl Executor for FailFirst {
        fn run(&mut self, attempt: Attempt) -> Running {
            self.0.push((attempt.task.id, attempt.number));
            Running::ended(if attempt.task.id == TaskId(1) && attempt.number == 1 {
                Err(ExecuteError::Machine {
                    task: "one".into(),
                    message: "retry".into(),
                })
            } else {
                Ok(Outcome {
                    id: attempt.task.id,
                    ..Outcome::default()
                })
            })
        }
    }
    let cancel = CancellationToken::new();
    let mut driver = Progress {
        cancel: cancel.clone(),
        deadline: None,
        heard: Vec::new(),
        woke: false,
    };
    let mut executor = FailFirst(Vec::new());
    let execution = Engine::new(&mut executor)
        .cancel(cancel)
        .options(options(2, Order::AsAsked))
        .retry_delay(Duration::from_secs(60))
        .run("backoff progress", &mut driver);
    assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
    assert_eq!(driver.heard, [TaskId(2)]);
    assert!(driver.woke);
    assert_eq!(executor.0, [(TaskId(1), 1), (TaskId(2), 1)]);
}

#[test]
fn retry_blocks_dependents() {
    let mut driver = Tasks {
        first: vec![task(1, &[]), task(2, &[1])],
        retries: 1,
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        exit_codes: HashMap::from([((1, 1), 137)]),
        ..Sleeper::default()
    };
    let execution = Engine::new(&mut executor)
        .options(options(4, Order::Finished))
        .run("retries", &mut driver);
    let graph = execution.into_result().expect("the run succeeds");
    assert_eq!(
        driver.heard,
        [(TaskId(1), 1, 137), (TaskId(1), 2, 0), (TaskId(2), 1, 0)]
    );
    assert_eq!(graph.nodes.len(), 2);
    assert_eq!(graph.nodes[0].exit_code, Some(0));
}

#[test]
fn collection_blocks_dependents() {
    let mut driver = Tasks {
        first: vec![task(1, &[]), task(2, &[1])],
        retries: 1,
        retry_success: Some(TaskId(1)),
        ..Tasks::default()
    };
    let mut finished = Retries::default();
    let mut executor = Sleeper::default();
    let execution = Engine::new(&mut executor)
        .options(options(4, Order::Finished))
        .observer(&mut finished)
        .run("output-retry", &mut driver);
    let graph = execution
        .into_result()
        .expect("output collection retry succeeds");
    assert_eq!(
        driver.heard,
        [(TaskId(1), 1, 0), (TaskId(1), 2, 0), (TaskId(2), 1, 0)]
    );
    assert_eq!(
        finished.0,
        [
            (TaskId(1), 1, false),
            (TaskId(1), 2, false),
            (TaskId(2), 1, false)
        ]
    );
    assert_eq!(graph.nodes.len(), 2);
    assert!(graph.nodes.iter().all(|node| node.exit_code == Some(0)));
}

struct Requests {
    first: Vec<Task>,
    next: HashMap<TaskId, Vec<Task>>,
}

impl Driver for Requests {
    fn language(&self) -> Language {
        Language::Snakemake
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        Ok(std::mem::take(&mut self.first))
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        Ok(self.next.remove(&outcome.id).unwrap_or_default())
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        Ok(())
    }
}

#[test]
fn retry_preserves_gates() {
    let cases = [
        (
            "initial duplicate",
            vec![task(1, &[]), task(1, &[])],
            TaskId(99),
            Vec::new(),
            TaskId(1),
            0,
        ),
        (
            "unrelated success",
            vec![task(1, &[]), task(2, &[])],
            TaskId(2),
            vec![task(1, &[])],
            TaskId(1),
            2,
        ),
        (
            "pending attempt",
            vec![task(1, &[]), task(2, &[])],
            TaskId(1),
            vec![task(2, &[])],
            TaskId(2),
            2,
        ),
        (
            "second completion retry",
            vec![task(1, &[])],
            TaskId(1),
            vec![task(1, &[]), task(1, &[])],
            TaskId(1),
            1,
        ),
    ];
    for (label, first, completed, next, duplicate, calls) in cases {
        let mut driver = Requests {
            first,
            next: HashMap::from([(completed, next)]),
        };
        let mut executor = Synchronous {
            calls: 0,
            cancel: None,
        };
        let execution = Engine::new(&mut executor)
            .options(options(2, Order::AsAsked))
            .run(label, &mut driver);
        assert!(
            matches!(execution.error, Some(ExecuteError::DuplicateTask(id)) if id == duplicate),
            "{label}: {:?}",
            execution.error
        );
        assert_eq!(executor.calls, calls, "{label}");
    }
}

#[test]
fn retries_prior_failures() {
    let mut driver = Requests {
        first: vec![task(1, &[]), task(2, &[])],
        next: HashMap::from([(TaskId(2), vec![task(1, &[])])]),
    };
    let mut executor = Sleeper {
        exit_codes: HashMap::from([((1, 1), 1)]),
        ..Sleeper::default()
    };
    let mut finished = Retries::default();
    let execution = Engine::new(&mut executor)
        .observer(&mut finished)
        .run("deferred failed retry", &mut driver);
    let graph = execution
        .into_result()
        .expect("existing failed retry remains permitted");
    assert_eq!(
        finished.0,
        [
            (TaskId(1), 1, false),
            (TaskId(2), 1, false),
            (TaskId(1), 2, false)
        ]
    );
    assert_eq!(graph.nodes.len(), 2);
    assert!(graph.nodes.iter().all(|node| node.exit_code == Some(0)));
}

#[test]
fn cancellation_stops_attempts() {
    let mut driver = Tasks {
        first: vec![task(1, &[]), task(2, &[])],
        ..Tasks::default()
    };
    let mut executor = Sleeper {
        sleep: HashMap::from([(1, 60_000), (2, 60_000)]),
        ..Sleeper::default()
    };
    let cancelled = executor.cancelled.clone();
    let token = CancellationToken::new();
    let stop = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        stop.cancel();
    });
    let begin = Instant::now();
    let execution = Engine::new(&mut executor)
        .options(options(2, Order::Finished))
        .cancel(token)
        .run("cancelled", &mut driver);
    assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
    assert!(begin.elapsed() < Duration::from_secs(10));
    let mut stopped = cancelled.lock().unwrap().clone();
    stopped.sort();
    assert_eq!(stopped, [TaskId(1), TaskId(2)]);
    assert!(
        execution
            .graph
            .nodes
            .iter()
            .all(|node| node.exit_code == Some(-1))
    );
}

/// Asks for fixed tasks at the start, notes the outcomes it hears, and drains the run after
/// the first failure, as Snakemake stops after a failed job.
#[derive(Default)]
struct Draining {
    first: Vec<Task>,
    heard: Vec<TaskId>,
    failed: bool,
}

impl Driver for Draining {
    fn language(&self) -> Language {
        Language::Snakemake
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        Ok(std::mem::take(&mut self.first))
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        self.heard.push(outcome.id);
        self.failed |= outcome.exit_code != 0;
        Ok(Vec::new())
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        match self.failed {
            true => Err(DriverError::new("a task failed")),
            false => Ok(()),
        }
    }

    fn draining(&self) -> bool {
        self.failed
    }
}

/// Runs a task for as long as it says, and holds the tasks that wait for their turn: task 3
/// waits until it is held, as a task that waits for its share of the machine.
#[derive(Default)]
struct Turns {
    held: CancellationToken,
    holds: usize,
}

impl Executor for Turns {
    fn run(&mut self, attempt: Attempt) -> Running {
        let id = attempt.task.id;
        let held = self.held.clone();
        Running::new(async move {
            match id.0 {
                1 => tokio::time::sleep(Duration::from_millis(10)).await,
                2 => tokio::time::sleep(Duration::from_millis(200)).await,
                _ => {
                    held.cancelled().await;
                    return Err(ExecuteError::Cancelled);
                }
            }
            let exit_code = if id.0 == 1 { 1 } else { 0 };
            Ok(Outcome {
                id,
                exit_code,
                ..Outcome::default()
            })
        })
    }

    fn hold(&mut self) {
        self.holds += 1;
        self.held.cancel();
    }
}

#[test]
fn draining_finishes_running() {
    // Task 1 fails while task 2 runs and task 3 waits for its turn; task 4 waits in the queue,
    // since at most three tasks are pending.
    let mut driver = Draining {
        first: vec![task(1, &[]), task(2, &[]), task(3, &[]), task(4, &[])],
        ..Draining::default()
    };
    let mut executor = Turns::default();
    let mut finished = Retries::default();
    let execution = Engine::new(&mut executor)
        .options(options(3, Order::Finished))
        .observer(&mut finished)
        .run("drain", &mut driver);
    let error = execution.error.expect("the run fails").to_string();
    assert_eq!(error, "a task failed");
    // The driver hears the failed task and the one that ran; task 3 never ran and task 4
    // never started.
    assert_eq!(driver.heard, [TaskId(1), TaskId(2)]);
    assert_eq!(executor.holds, 1);
    let ended: Vec<TaskId> = finished.0.iter().map(|(id, _, _)| *id).collect();
    assert_eq!(ended, [TaskId(1), TaskId(3), TaskId(2)]);
    assert_eq!(execution.graph.nodes[2].exit_code, Some(-1));
}

struct Synchronous {
    calls: usize,
    cancel: Option<CancellationToken>,
}

impl Executor for Synchronous {
    fn run(&mut self, attempt: Attempt) -> Running {
        self.calls += 1;
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        Running::ended(Ok(Outcome {
            id: attempt.task.id,
            ..Outcome::default()
        }))
    }
}

#[test]
fn cancels_synchronous_admission() {
    for pre_cancelled in [true, false] {
        let cancel = CancellationToken::new();
        if pre_cancelled {
            cancel.cancel();
        }
        let mut driver = Tasks {
            first: vec![task(1, &[]), task(2, &[])],
            ..Tasks::default()
        };
        let mut executor = Synchronous {
            calls: 0,
            cancel: Some(cancel.clone()),
        };
        let mut finished = Retries::default();
        let execution = Engine::new(&mut executor)
            .options(options(2, Order::AsAsked))
            .observer(&mut finished)
            .cancel(cancel)
            .run("synchronous", &mut driver);
        assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
        assert_eq!(executor.calls, usize::from(!pre_cancelled));
        assert!(driver.heard.is_empty());
        assert_eq!(finished.0.len(), executor.calls);
        assert!(
            execution
                .graph
                .nodes
                .iter()
                .take(executor.calls)
                .all(|node| node.exit_code == Some(0))
        );
        assert_eq!(driver.first.is_empty(), !pre_cancelled);
    }
}

#[test]
fn cancellation_prevents_success() {
    let cancel = CancellationToken::new();
    let mut driver = Tasks {
        cancel_on_finish: Some(cancel.clone()),
        ..Tasks::default()
    };
    let mut executor = Synchronous {
        calls: 0,
        cancel: None,
    };
    let execution = Engine::new(&mut executor)
        .cancel(cancel)
        .run("finish", &mut driver);
    assert!(matches!(execution.error, Some(ExecuteError::Cancelled)));
}

#[test]
fn bounds_panic_failure() {
    struct Panics;
    impl Executor for Panics {
        fn run(&mut self, _attempt: Attempt) -> Running {
            Running::new(async { panic!("executor panic regression") })
        }
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut driver = Tasks {
            first: vec![task(1, &[])],
            ..Tasks::default()
        };
        let mut finished = Retries::default();
        let execution = Engine::new(&mut Panics)
            .observer(&mut finished)
            .run("panic", &mut driver);
        sender.send((execution, finished.0)).unwrap();
    });
    let (execution, finished) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("a panic must not strand its pending attempt");
    worker.join().unwrap();
    assert!(matches!(
        execution.error,
        Some(ExecuteError::Executor { .. })
    ));
    assert_eq!(execution.graph.nodes[0].exit_code, Some(-1));
    assert_eq!(finished, [(TaskId(1), 1, false)]);
}

#[test]
fn draining_skips_retries() {
    struct Failures(Vec<TaskId>);
    impl Executor for Failures {
        fn run(&mut self, attempt: Attempt) -> Running {
            self.0.push(attempt.task.id);
            Running::ended(if attempt.task.id == TaskId(1) {
                Ok(Outcome {
                    id: attempt.task.id,
                    exit_code: 1,
                    ..Outcome::default()
                })
            } else {
                Err(ExecuteError::Machine {
                    task: attempt.task.name.clone(),
                    message: "machine failed".into(),
                })
            })
        }
    }
    let mut driver = Draining {
        first: vec![task(1, &[]), task(2, &[])],
        ..Draining::default()
    };
    let mut executor = Failures(Vec::new());
    let mut finished = Retries::default();
    let execution = Engine::new(&mut executor)
        .options(options(2, Order::AsAsked))
        .observer(&mut finished)
        .run("draining-machine", &mut driver);
    assert_eq!(execution.error.unwrap().to_string(), "a task failed");
    assert_eq!(executor.0, [TaskId(1), TaskId(2)]);
    assert_eq!(finished.0, [(TaskId(1), 1, false), (TaskId(2), 1, false)]);
    assert_eq!(execution.graph.nodes[1].exit_code, Some(-1));
}

#[test]
fn draining_drops_planned() {
    // Task 1 fails only once task 2 waits for its retry after a machine failure, so the run
    // drains before that retry is due.
    struct Planned {
        calls: Vec<TaskId>,
        planned: CancellationToken,
    }
    impl Executor for Planned {
        fn run(&mut self, attempt: Attempt) -> Running {
            let id = attempt.task.id;
            self.calls.push(id);
            if id == TaskId(2) {
                return Running::ended(Err(ExecuteError::Machine {
                    task: attempt.task.name.clone(),
                    message: "machine failed".into(),
                }));
            }
            let planned = self.planned.clone();
            Running::new(async move {
                planned.cancelled().await;
                Ok(Outcome {
                    id,
                    exit_code: 1,
                    ..Outcome::default()
                })
            })
        }
    }
    struct Watch {
        finished: Vec<(TaskId, u32, bool)>,
        planned: CancellationToken,
    }
    impl Observer for Watch {
        fn event(&mut self, event: Event<'_>) {
            if let Event::Finished {
                outcome,
                attempt,
                retried,
            } = event
            {
                self.finished.push((outcome.id, attempt, retried));
                if retried {
                    self.planned.cancel();
                }
            }
        }
    }
    let planned = CancellationToken::new();
    let mut driver = Draining {
        first: vec![task(1, &[]), task(2, &[])],
        ..Draining::default()
    };
    let mut executor = Planned {
        calls: Vec::new(),
        planned: planned.clone(),
    };
    let mut watch = Watch {
        finished: Vec::new(),
        planned,
    };
    let execution = Engine::new(&mut executor)
        .options(options(2, Order::Finished))
        .retry_delay(Duration::from_secs(60))
        .observer(&mut watch)
        .run("draining-planned", &mut driver);
    assert_eq!(execution.error.unwrap().to_string(), "a task failed");
    assert_eq!(executor.calls, [TaskId(1), TaskId(2)]);
    assert_eq!(
        watch.finished,
        [(TaskId(2), 1, true), (TaskId(1), 1, false)]
    );
}

#[test]
fn preserves_failure_cause() {
    struct Hook {
        calls: usize,
        events: Arc<Mutex<Vec<String>>>,
    }
    impl Driver for Hook {
        fn language(&self) -> Language {
            Language::Snakemake
        }
        fn start(&mut self) -> Result<Vec<Task>, DriverError> {
            Ok(vec![task(1, &[]), task(2, &[])])
        }
        fn complete(&mut self, _outcome: Outcome) -> Result<Vec<Task>, DriverError> {
            Err(DriverError::new("original failure"))
        }
        fn finish(&mut self) -> Result<(), DriverError> {
            Ok(())
        }
        fn failed(&mut self, error: &ExecuteError) -> Result<(), DriverError> {
            self.calls += 1;
            assert_eq!(error.to_string(), "original failure");
            self.events.lock().unwrap().push("hook".into());
            Err(DriverError::new("secondary failure"))
        }
    }
    struct Events(Arc<Mutex<Vec<String>>>);
    impl Observer for Events {
        fn event(&mut self, event: Event<'_>) {
            let event = match event {
                Event::Finished { outcome, .. } => format!("finished {}", outcome.id),
                Event::Ended { .. } => "ended".into(),
                _ => return,
            };
            self.0.lock().unwrap().push(event);
        }
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut driver = Hook {
        calls: 0,
        events: events.clone(),
    };
    let mut observer = Events(events.clone());
    let mut executor = Synchronous {
        calls: 0,
        cancel: None,
    };
    let execution = Engine::new(&mut executor)
        .options(options(2, Order::AsAsked))
        .observer(&mut observer)
        .run("hooks", &mut driver);
    assert_eq!(driver.calls, 1);
    assert_eq!(execution.error.unwrap().to_string(), "original failure");
    assert_eq!(
        execution.failure_hook_error.unwrap().message,
        "secondary failure"
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["finished 1", "finished 2", "hook", "ended"]
    );
    assert!(
        execution
            .graph
            .nodes
            .iter()
            .all(|node| node.exit_code == Some(0))
    );
}
