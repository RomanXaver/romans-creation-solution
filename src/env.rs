use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::paths;

const SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const SKIPPED_VARS: [&str; 4] = ["SHLVL", "PWD", "OLDPWD", "_"];

pub fn load_login_shell_env() -> Result<()> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let mut child = Command::new(&shell)
        .args(["-l", "-i", "-c", "env -0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start {shell}"))?;
    let mut stdout = child.stdout.take().context("shell stdout is not piped")?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout.read_to_end(&mut output).map(|_| output);
        let _ = sender.send(result);
    });
    let output = match receiver.recv_timeout(SHELL_TIMEOUT) {
        Ok(output) => output.context("failed to read the shell output")?,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{shell} did not print its environment within {SHELL_TIMEOUT:?}");
        }
    };
    let status = child.wait()?;
    if !status.success() {
        bail!("{shell} exited with {status}");
    }
    for (key, value) in parse_env_output(&output) {
        unsafe { std::env::set_var(key, value) };
    }
    Ok(())
}

pub fn task_env(repo: &str) -> HashMap<String, String> {
    HashMap::from([(
        "CARGO_TARGET_DIR".to_string(),
        paths::cargo_target_dir(repo).to_string_lossy().into_owned(),
    )])
}

pub(crate) fn parse_env_output(output: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(output)
        .split('\0')
        .filter_map(|entry| entry.split_once('='))
        .filter(|(key, _)| !key.is_empty() && !SKIPPED_VARS.contains(key))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_env_points_cargo_target_dir_at_the_shared_build_folder() {
        let env = task_env("my-repo");

        assert_eq!(
            env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some(paths::cargo_target_dir("my-repo").to_str().unwrap())
        );
    }

    #[test]
    fn parser_keeps_values_with_equals_signs_and_newlines() {
        let output = b"A=1\0B=x=y\0C=line one\nline two\0";

        let vars = parse_env_output(output);

        assert_eq!(
            vars,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x=y".to_string()),
                ("C".to_string(), "line one\nline two".to_string()),
            ]
        );
    }

    #[test]
    fn parser_skips_shell_bookkeeping_variables() {
        let output = b"SHLVL=2\0PWD=/tmp\0OLDPWD=/\0_=/usr/bin/env\0PATH=/bin\0";

        let vars = parse_env_output(output);

        assert_eq!(vars, vec![("PATH".to_string(), "/bin".to_string())]);
    }
}
