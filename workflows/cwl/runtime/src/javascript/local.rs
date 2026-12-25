//! Runs the JavaScript worker as a process on this machine, within limits of the kernel.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::hint::black_box;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use executor::CancellationToken;
use rustix::process::{Resource, Rlimit, setrlimit};

use crate::javascript::budget::MEMORY_LIMIT;
use crate::javascript::helper::{FRAME_LIMIT, Failure, serve};
use crate::value::Value;

/// The only argument of the program that [`local_worker_main`] serves.
pub const WORKER_ARGUMENT: &str = "__cwl-js-local-worker";

/// The stack of an evaluation, a part of the memory limit.
const STACK_LIMIT: usize = 8 << 20;

/// A worker process, which ends when this is dropped or its token is cancelled.
pub(crate) struct LocalProcess {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    errors: ChildStderr,
    cancel: CancellationToken,
    /// Kills the process once the token is cancelled, and waits for its end.
    reaper: Option<JoinHandle<io::Result<ExitStatus>>>,
}

impl LocalProcess {
    pub(crate) fn start(program: &Path, cancel: CancellationToken) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let cancelled = cancel.clone();
        // The thread comes first, so that no process is without one that waits for it.
        let (started, start) = mpsc::channel::<Child>();
        let reaper = thread::Builder::new().spawn(move || {
            let mut child = start.recv().map_err(io::Error::other)?;
            runtime.block_on(cancelled.cancelled());
            let _ = child.kill();
            child.wait()
        })?;
        let mut child = Command::new(program)
            .arg(WORKER_ARGUMENT)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        started.send(child).map_err(io::Error::other)?;
        let (Some(input), Some(output), Some(errors)) = pipes else {
            return Err(io::Error::other("the JavaScript worker has no pipes"));
        };
        Ok(Self {
            input,
            output: BufReader::new(output),
            errors,
            cancel,
            reaper: Some(reaper),
        })
    }

    /// Sends one line and gives the line that answers it, or says which limit ended the
    /// process. The token is cancelled at the time `limit`.
    pub(crate) fn exchange(&mut self, request: &str, limit: Duration) -> Result<String, String> {
        let mut line = Vec::new();
        let read = (self.input.write_all(request.as_bytes()))
            .and_then(|()| self.input.write_all(b"\n"))
            .and_then(|()| {
                let frame = FRAME_LIMIT as u64 + 1;
                let mut output = Read::by_ref(&mut self.output).take(frame);
                output.read_until(b'\n', &mut line)
            });
        let late = self.cancel.is_cancelled();
        if !late && read.is_ok() && line.pop() == Some(b'\n') {
            return String::from_utf8(line).map_err(|error| error.to_string());
        }
        let ended = self.stop();
        if late {
            return Err(format!("the code ran longer than its limit of {limit:?}"));
        }
        let mut errors = Vec::new();
        let _ = Read::by_ref(&mut self.errors)
            .take(4096)
            .read_to_end(&mut errors);
        let errors = String::from_utf8_lossy(&errors);
        // Both limits abort the process, and only these texts of Rust tell them apart.
        Err(if errors.contains("memory allocation of") {
            let limit = MEMORY_LIMIT >> 20;
            format!("the code needs more than its limit of {limit} MiB of memory")
        } else if errors.contains("overflowed its stack") {
            let limit = STACK_LIMIT >> 20;
            format!("the code is nested too deeply for its limit of {limit} MiB of stack")
        } else {
            let ended = ended.map_or_else(|error| error.to_string(), |status| status.to_string());
            format!(
                "the JavaScript worker ended with {ended}: {}",
                errors.trim()
            )
        })
    }

    fn stop(&mut self) -> io::Result<ExitStatus> {
        self.cancel.cancel();
        match self.reaper.take().map(JoinHandle::join) {
            Some(Ok(status)) => status,
            _ => Err(io::Error::other("an unknown status")),
        }
    }
}

impl Drop for LocalProcess {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Evaluates the JavaScript of one run for the process that started this one, until that
/// closes the standard input. Call it first in `main`, as it limits the whole process and
/// closes all its files but the standard streams.
pub fn local_worker_main() -> Result<(), String> {
    limit_process()
        .and_then(|()| serve(evaluate))
        .inspect_err(|error| {
            let _ = writeln!(io::stdout(), "{}", serde_json::json!({"boundary": error}));
        })
}

fn limit_process() -> Result<(), String> {
    for (resource, limit) in [
        (Resource::Core, 0),
        (Resource::Fsize, 0),
        // Not the address space, as that counts the code of the program too.
        (Resource::Data, MEMORY_LIMIT),
    ] {
        let limits = Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        };
        setrlimit(resource, limits).map_err(|error| {
            format!("cannot limit {resource:?} of the JavaScript worker: {error}")
        })?;
    }
    let mut probe = Vec::<u8>::new();
    let room = probe.try_reserve_exact(MEMORY_LIMIT as usize);
    if room.is_ok() && black_box(&probe).capacity() > 0 {
        return Err("this kernel does not limit the memory of the JavaScript worker".into());
    }
    let files = Path::new("/proc/self/fd");
    let numbers: Vec<_> = std::fs::read_dir(files)
        .map_err(|error| format!("cannot list the files of the JavaScript worker: {error}"))?
        .filter_map(|file| file.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    // The list also names the file by which it was read, which is closed by now.
    let open = |number: &i32| *number > 2 && files.join(number.to_string()).is_symlink();
    for number in numbers.into_iter().filter(open) {
        // SAFETY: nothing in this process uses a file yet, so these came from its parent.
        unsafe { rustix::io::close(number) };
    }
    Ok(())
}

/// Evaluates in a thread of its own, whose stack has a known size and whose end frees all
/// that the garbage collector still holds.
fn evaluate(library: &[String], variables: &[(&str, &str)], body: &str) -> Result<Value, Failure> {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(STACK_LIMIT)
            .spawn_scoped(scope, || {
                crate::javascript::evaluate_literals(library, variables, body)
            })
            .map_err(|error| Failure::Boundary(error.to_string()))?
            .join()
            .map_err(|_| Failure::Boundary("the JavaScript engine panicked".into()))?
    })
}
