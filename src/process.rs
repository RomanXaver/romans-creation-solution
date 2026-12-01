use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_process::{Child, Command};

pub const KILL_DELAY: Duration = Duration::from_millis(100);
const GROUP_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const GROUP_EXIT_POLL: Duration = Duration::from_millis(10);

pub struct GroupProcess {
    pub child: Child,
}

impl GroupProcess {
    pub fn spawn(mut command: std::process::Command) -> io::Result<Self> {
        command.process_group(0);
        let child = Command::from(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { child })
    }

    pub fn group(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    pub async fn terminate(mut self) {
        let group = self.group();
        terminate_group(group);
        if let Err(error) = self.child.status().await {
            log::warn!("could not wait for process {group}: {error}");
        }
        wait_until_group_exits(group);
    }
}

fn wait_until_group_exits(group: libc::pid_t) {
    let deadline = Instant::now() + GROUP_EXIT_TIMEOUT;
    while unsafe { libc::killpg(group, 0) } == 0 {
        if Instant::now() >= deadline {
            log::warn!("process group {group} is still running");
            return;
        }
        std::thread::sleep(GROUP_EXIT_POLL);
    }
}

impl Drop for GroupProcess {
    fn drop(&mut self) {
        terminate_group(self.group());
    }
}

pub fn terminate_group(group: libc::pid_t) {
    unsafe { libc::killpg(group, libc::SIGTERM) };
    std::thread::spawn(move || {
        std::thread::sleep(KILL_DELAY);
        unsafe { libc::killpg(group, libc::SIGKILL) };
    });
}

pub fn terminate_group_later(group: libc::pid_t) {
    std::thread::spawn(move || {
        std::thread::sleep(KILL_DELAY);
        terminate_group(group);
    });
}

#[cfg(test)]
mod tests {
    use futures::io::BufReader;
    use futures::{AsyncBufReadExt as _, StreamExt as _};

    use super::*;

    fn spawn_with_sleeper() -> (GroupProcess, libc::pid_t) {
        spawn_script("sleep 30 & echo $!; wait")
    }

    fn spawn_script(script: &str) -> (GroupProcess, libc::pid_t) {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]);
        let mut process = GroupProcess::spawn(command).unwrap();
        let stdout = process.child.stdout.take().unwrap();
        let line = futures::executor::block_on(BufReader::new(stdout).lines().next())
            .unwrap()
            .unwrap();
        (process, line.trim().parse().unwrap())
    }

    fn assert_stops(pid: libc::pid_t) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(Instant::now() < deadline, "process {pid} is still alive");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn dropping_a_group_process_stops_its_children() {
        let (process, sleeper) = spawn_with_sleeper();

        drop(process);

        assert_stops(sleeper);
    }

    #[test]
    fn terminating_a_group_later_stops_its_children() {
        let (process, sleeper) = spawn_with_sleeper();

        terminate_group_later(process.group());

        assert_stops(sleeper);
        drop(process);
    }

    #[test]
    fn terminating_returns_only_after_the_whole_group_has_exited() {
        let (process, sleeper) =
            spawn_script("sh -c 'trap \"\" TERM; echo $$; exec sleep 30' & wait");

        futures::executor::block_on(process.terminate());

        assert_ne!(unsafe { libc::kill(sleeper, 0) }, 0, "{sleeper} is alive");
    }
}
