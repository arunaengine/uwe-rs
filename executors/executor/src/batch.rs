//! What the cloud batch executors share: where a job finds the uwe helper, and the job command
//! that stages the inputs in, runs the wrapper of the task and sends the outputs back.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use config_file::{ConfigError, Table};
use task_model::{RunAs, TaskSpec};

use crate::daemon::DAEMON_ENV;
use crate::job::{ExecutorError, Job};
use crate::registry::ImageConfigs;
use crate::wrapper::timed;

/// The folder of the container where each job makes the folder of its attempt, by default.
pub const TASK_FOLDER: &str = "/tmp/uwe";

/// Where a job finds the static uwe binary that stages the files of its task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Helper {
    /// A path on the hosts, like a folder of their machine image; the job mounts its folder
    /// read-only.
    Path(String),
    /// An address that the job downloads with `curl` or `wget`, and the SHA-256 of the file.
    Download { url: String, sha256: String },
}

/// Where the jobs get the uwe binary: `helper_path` on the hosts, or `helper_url` with its
/// `helper_sha256`.
pub fn helper(table: &Table<'_>) -> Result<Option<Helper>, ConfigError> {
    let (path, url) = (table.text("helper_path")?, table.text("helper_url")?);
    match (path, url, table.text("helper_sha256")?) {
        (None, None, None) => Ok(None),
        (Some(path), None, None) if path.starts_with('/') => Ok(Some(Helper::Path(path))),
        (Some(_), None, None) => Err(table.invalid("helper_path", "must be an absolute path")),
        (None, Some(url), Some(sha256))
            if sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            let sha256 = sha256.to_ascii_lowercase();
            Ok(Some(Helper::Download { url, sha256 }))
        }
        (None, Some(_), _) => Err(table.invalid(
            "helper_sha256",
            "must be the SHA-256 of the file at helper_url, as 64 hex digits",
        )),
        _ => Err(table.invalid(
            "helper_path",
            "takes no helper_url; name the binary on the hosts or the address to download",
        )),
    }
}

/// Refuses what a job of `service` cannot do for an Argo task, as it runs as the user of its
/// image and keeps the entrypoint of its image around its command.
pub async fn admit(
    service: &str,
    spec: &TaskSpec,
    configs: &ImageConfigs,
) -> Result<(), ExecutorError> {
    let refuse = |why: &str| Err(ExecutorError::Unsupported(format!("{service} {why}")));
    if spec.environment.contains_key(DAEMON_ENV) {
        return refuse("cannot run a daemon, which other tasks reach and the run stops");
    }
    let Some(run_as) = spec.run_as else {
        return Ok(());
    };
    if run_as != RunAs::default() {
        return refuse(
            "runs a task as the user of its image; it cannot set runAsUser or runAsGroup",
        );
    }
    let made = spec.outputs.iter().map(|rule| &rule.pattern);
    if made
        .chain(spec.inputs.iter().map(|input| &input.path))
        .any(|path| !path.starts_with('/'))
    {
        return refuse("cannot take a relative path of an Argo task; name absolute paths");
    }
    if let Some(image) = spec.image.as_ref().filter(|_| !spec.replaces_entrypoint)
        && !configs.get(&image.reference).await?.entrypoint.is_empty()
    {
        return refuse(
            "cannot give the arguments of a container without a command to the entrypoint of its image",
        );
    }
    Ok(())
}

/// Refuses a task that needs files at a path that is `closed` to them, with `message`, whose
/// `{}` stands for the path.
pub fn confine(
    job: Job<'_>,
    message: &str,
    closed: impl Fn(&Path) -> bool,
) -> Result<(), ExecutorError> {
    match crate::remote::outside(job).find(|path| closed(path)) {
        None => Ok(()),
        Some(path) => Err(ExecutorError::Unsupported(
            message.replace("{}", &path.to_string_lossy()),
        )),
    }
}

/// Whether the user that a service runs a task as may not write there, as all may in `/tmp`.
pub fn foreign(path: &Path) -> bool {
    !path.starts_with("/tmp")
}

/// Why a task whose files would stay on a volume of the settings does not run.
pub const VOLUME: &str =
    "a volume of the settings holds {}, where the files of the task would stay";

/// Where the job gets the helper.
#[derive(Clone, Copy, Debug)]
pub enum Source<'a> {
    /// A path that the job definition mounts from the host.
    Path(&'a str),
    /// An address to download with `curl` or `wget`, the SHA-256 of the file, and the machine
    /// it runs on, as `uname -m` names it, when that is known.
    Download {
        url: &'a str,
        sha256: &'a str,
        machine: Option<&'a str>,
    },
    /// A file that the job got before it started, like an Azure Batch resource file, with the
    /// SHA-256 and machine as for a download.
    Fetched {
        path: &'a str,
        sha256: &'a str,
        machine: Option<&'a str>,
    },
}

/// Gets the helper `$3` with the SHA-256 `$4` next to the folder `$1` of the attempt.
const DOWNLOAD: &str = "helper=\"$1.uwe\"\n{ curl -fsSL -o \"$helper\" \"$3\" || wget -q -O \
                        \"$helper\" \"$3\"; } && echo \"$4  $helper\" | sha256sum -c - > \
                        /dev/null && chmod +x \"$helper\" || { echo \"uwe: cannot get the \
                        helper; the image needs curl or wget and sha256sum\" >&2; exit 125; }\n";

/// Checks the helper `$3` that the job got against its SHA-256 `$4`.
const FETCHED: &str = "helper=\"$3\"\necho \"$4  $helper\" | sha256sum -c - > /dev/null || { echo \
                       \"uwe: the helper does not match its SHA-256; the image needs sha256sum\" \
                       >&2; exit 125; }\n";

/// The words of the job command for the folder `root` of the attempt in the container, the
/// plan at `plan`, and a task that may run `seconds`.
pub fn command(root: &str, plan: &str, source: Source<'_>, seconds: Option<u64>) -> Vec<String> {
    let mut script = String::from("mkdir -p \"$1\" || exit 125\n");
    let mut words = vec![root.to_owned(), plan.to_owned()];
    match source {
        Source::Path(path) => {
            script.push_str("helper=\"$3\"\n");
            words.push(path.to_owned());
        }
        Source::Download {
            url,
            sha256,
            machine,
        } => {
            script.push_str(&same_machine(machine));
            script.push_str(DOWNLOAD);
            words.extend([url.to_owned(), sha256.to_owned()]);
        }
        Source::Fetched {
            path,
            sha256,
            machine,
        } => {
            script.push_str(&same_machine(machine));
            script.push_str(FETCHED);
            words.extend([path.to_owned(), sha256.to_owned()]);
        }
    }
    let run = timed("sh \"$1/control/wrapper.sh\" within", seconds).replace('\n', "\n    ");
    script.push_str(&format!(
        "if \"$helper\" __stage in \"$1\" \"$2\"; then\n    {}\nelse\n    status=125\nfi\n\
         \"$helper\" __stage out \"$1\" || exit 125\nexit \"$status\"\n",
        run.trim_end()
    ));
    let mut command = vec!["sh".to_owned(), "-c".to_owned(), script, "uwe".to_owned()];
    command.extend(words);
    command
}

/// A line that stops the job on a host of another machine than `machine`, as a static binary
/// runs only on its own; empty when the machine is not known.
fn same_machine(machine: Option<&str>) -> String {
    machine.map_or(String::new(), |machine| {
        format!(
            "[ \"$(uname -m)\" = {machine} ] || {{ echo \"uwe: the helper runs on {machine}, but \
             this host is $(uname -m)\" >&2; exit 125; }}\n"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Argo task that leaves the user to its image runs, unless it gives arguments to the
    /// entrypoint of the image; every other user and daemons are refused.
    #[tokio::test]
    async fn admits_argo_tasks() {
        let entrypoint = |words: &[&str]| crate::registry::ImageConfig {
            entrypoint: words.iter().map(|word| (*word).to_owned()).collect(),
            ..Default::default()
        };
        let known = [("plain", entrypoint(&[])), ("tool", entrypoint(&["/tool"]))];
        let configs = ImageConfigs::known(known.map(|(name, config)| (name.to_owned(), config)));
        let user = |user| Some(RunAs { user, group: None });
        for (run_as, replaces, image, daemon, refusal) in [
            (None, false, "tool", false, ""),
            (user(None), true, "relative", false, "a relative path"),
            (user(None), true, "tool", false, ""),
            (user(None), false, "plain", false, ""),
            (user(None), false, "tool", false, "to the entrypoint"),
            (user(Some(0)), true, "plain", false, "runAsUser"),
            (user(None), true, "plain", true, "daemon"),
        ] {
            let mut spec: TaskSpec = serde_json::from_value(serde_json::json!({
                "format": task_model::FORMAT, "namespace": "", "image": {"reference": image, "platform": null},
                "arguments": ["a"], "workdir": null, "environment": {}, "inputs": [],
                "outputs": [], "stdin": null, "replaces_entrypoint": replaces,
            }))
            .expect("a specification");
            spec.run_as = run_as;
            let pattern = if image == "relative" {
                "out.txt"
            } else {
                "/tmp/out.txt"
            };
            spec.outputs = vec![task_model::OutputRule {
                pattern: pattern.into(),
            }];
            if daemon {
                let settings = task_model::EnvironmentValue::Literal("{}".into());
                spec.environment.insert(DAEMON_ENV.into(), settings);
            }
            let admitted = admit("Service", &spec, &configs).await;
            let message = admitted.map_or_else(|error| error.to_string(), |()| String::new());
            let expected = message.is_empty() == refusal.is_empty() && message.contains(refusal);
            assert!(expected, "{refusal:?}: {message:?}");
        }
    }

    #[test]
    fn runs_through_helper() {
        let words = command("/tmp/uwe/a", "https://plan", Source::Path("/opt/uwe"), None);
        assert_eq!(words[..2], ["sh", "-c"]);
        assert_eq!(
            words[3..],
            ["uwe", "/tmp/uwe/a", "https://plan", "/opt/uwe"]
        );
        let expected = "mkdir -p \"$1\" || exit 125\nhelper=\"$3\"\n\
            if \"$helper\" __stage in \"$1\" \"$2\"; then\n    \
            sh \"$1/control/wrapper.sh\" within\n    status=$?\nelse\n    status=125\nfi\n\
            \"$helper\" __stage out \"$1\" || exit 125\nexit \"$status\"\n";
        assert_eq!(words[2], expected);
        let source = Source::Download {
            url: "https://staging/uwe",
            sha256: "ab",
            machine: Some("x86_64"),
        };
        let words = command("/tmp/uwe/a", "https://plan", source, Some(60));
        assert_eq!(words[6..], ["https://staging/uwe", "ab"]);
        assert!(
            words[2].contains("[ \"$(uname -m)\" = x86_64 ]"),
            "{}",
            words[2]
        );
        assert!(words[2].contains("sha256sum -c -"), "{}", words[2]);
        assert!(words[2].contains("sleep 60"), "{}", words[2]);
        let source = Source::Fetched {
            path: "./uwe",
            sha256: "cd",
            machine: None,
        };
        let words = command("/tmp/uwe/a", "plan.json", source, None);
        assert_eq!(words[6..], ["./uwe", "cd"]);
        assert!(words[2].contains("helper=\"$3\"\necho \"$4  $helper\" | sha256sum"));
        assert!(!words[2].contains("uname"), "{}", words[2]);
    }
}
