use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use std::time::Duration;

use anyhow::{Context as _, Result, bail};

const TIMEOUT: Duration = Duration::from_secs(120);

pub fn run(program: &str, args: &[&str], cwd: &Path) -> Result<String> {
    run_with_input(program, args, cwd, None)
}

pub fn run_with_input(
    program: &str,
    args: &[&str],
    cwd: &Path,
    input: Option<&str>,
) -> Result<String> {
    run_with_timeout(program, args, cwd, input, TIMEOUT)
}

fn run_with_timeout(
    program: &str,
    args: &[&str],
    cwd: &Path,
    input: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    let command_line = command_line(program, args);
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {command_line}"))?;
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        pipe.write_all(input.as_bytes())
            .with_context(|| format!("write to {command_line}"))?;
    }
    let stdout = read_in_background(child.stdout.take().context("stdout is not piped")?);
    let stderr = read_in_background(child.stderr.take().context("stderr is not piped")?);
    let stdout = match stdout.recv_timeout(timeout) {
        Ok(output) => output.with_context(|| format!("read {command_line}"))?,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{command_line} timed out after {timeout:?}");
        }
    };
    let status = child
        .wait()
        .with_context(|| format!("run {command_line}"))?;
    if !status.success() {
        let stderr = stderr.recv().ok().and_then(Result::ok).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr);
        let stdout = String::from_utf8_lossy(&stdout);
        let reason = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("{command_line} failed: {reason}");
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn read_in_background(mut pipe: impl Read + Send + 'static) -> Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let result = pipe.read_to_end(&mut output).map(|_| output);
        let _ = sender.send(result);
    });
    receiver
}

fn command_line(program: &str, args: &[&str]) -> String {
    let words = args.iter().take_while(|arg| !arg.starts_with('-')).take(2);
    std::iter::once(&program)
        .chain(words)
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_returns_stdout_of_the_program_in_the_given_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "").unwrap();

        let out = run("ls", &[], dir.path()).unwrap();

        assert_eq!(out, "marker\n");
    }

    #[test]
    fn run_errors_carry_the_command_and_its_stderr() {
        let dir = tempfile::tempdir().unwrap();

        let error = run("sh", &["-c", "echo broken >&2; exit 3"], dir.path()).unwrap_err();

        assert_eq!(error.to_string(), "sh failed: broken");
    }

    #[test]
    fn the_command_in_errors_names_the_subcommand_but_not_long_arguments() {
        assert_eq!(
            command_line("gh", &["api", "graphql", "-f", "query=long"]),
            "gh api graphql"
        );
    }

    #[test]
    fn a_command_that_runs_too_long_is_killed_with_a_timeout_error() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();

        let error = run_with_timeout(
            "sleep",
            &["5"],
            dir.path(),
            None,
            Duration::from_millis(100),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "sleep 5 timed out after 100ms");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn run_with_input_feeds_stdin() {
        let dir = tempfile::tempdir().unwrap();

        let out = run_with_input("cat", &[], dir.path(), Some("body")).unwrap();

        assert_eq!(out, "body");
    }
}
