// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use ohno::{IntoAppError, app_err};
use tokio::time::Instant;

/// Runs one process group with bounded, concurrently drained output.
pub(crate) async fn run(
    command: offspring::Command,
    operation: &'static str,
    output_limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ohno::AppError> {
    run_classified(command, operation, output_limit, deadline, |_| None).await
}

/// Runs one process group and replaces arbitrary stderr with a stable error category.
pub(crate) async fn run_classified(
    command: offspring::Command,
    operation: &'static str,
    output_limit: usize,
    deadline: Instant,
    classify_stderr: impl Fn(&str) -> Option<&'static str> + Send + 'static,
) -> Result<Vec<u8>, ohno::AppError> {
    let cancel = offspring::CancelToken::new();
    let _cancel_guard = CancelOnDrop(cancel.clone());
    let limit = offspring::CaptureLimit::new(output_limit.saturating_add(1), 0);
    let command = command
        .stdin(offspring::Stdin::null())
        .stdout(offspring::Stdio::capture_with(limit))
        .stderr(offspring::Stdio::capture_with(limit))
        .cancel_token(&cancel);
    let output = tokio::task::spawn_blocking(move || {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(app_err!("{operation} timed out"));
        };
        if remaining.is_zero() {
            return Err(app_err!("{operation} timed out"));
        }
        offspring::Launcher::new()
            .run(command.timeout(remaining))
            .map_err(|error| match error.kind() {
                offspring::ErrorKind::TimedOut => app_err!("{operation} timed out: process_timeout"),
                offspring::ErrorKind::Cancelled => app_err!("{operation} cancelled: process_cancelled"),
                _ => app_err!("{operation} failed: process_launch_failed"),
            })
    })
    .await
    .into_app_err_with(|| format!("joining {operation}"))??;
    if output.stdout().total_len() > output_limit as u64 || output.stderr().total_len() > output_limit as u64 {
        return Err(app_err!("{operation} output exceeded its size limit"));
    }
    if !output.status().success() {
        let stderr = output.stderr().to_string_lossy();
        let category = classify_stderr(&stderr).unwrap_or("process_failed");
        return Err(app_err!("{operation} failed: {category}"));
    }
    Ok(output.stdout().to_bytes())
}

/// Requests process-tree termination when an asynchronous caller drops the operation.
#[derive(Debug)]
struct CancelOnDrop(offspring::CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    #[cfg(unix)]
    use std::process::Stdio;
    use std::time::Duration;

    use super::run;

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore = "subprocess cleanup is unsupported by Miri")]
    async fn timeout_terminates_parent_and_child_process_tree() {
        let work = tempfile::tempdir().expect("process tree test directory");
        let pid_path = work.path().join("processes.pid");
        let command = process_tree_command(&pid_path);

        let error = run(
            command,
            "process tree test",
            1024,
            tokio::time::Instant::now() + Duration::from_secs(3),
        )
        .await
        .expect_err("long-running process tree times out");

        assert!(error.to_string().contains("timed out"), "{error}");
        let (parent_pid, child_pid) = read_process_ids(&pid_path);
        wait_for_process_exit(parent_pid);
        wait_for_process_exit(child_pid);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore = "subprocess cleanup is unsupported by Miri")]
    async fn future_cancellation_terminates_parent_and_child_process_tree() {
        let work = tempfile::tempdir().expect("process tree test directory");
        let pid_path = work.path().join("processes.pid");
        let task = tokio::spawn(run(
            process_tree_command(&pid_path),
            "cancelled process tree test",
            1024,
            tokio::time::Instant::now() + Duration::from_mins(1),
        ));
        wait_for_file(&pid_path).await;
        let (parent_pid, child_pid) = read_process_ids(&pid_path);

        task.abort();
        _ = task.await;
        wait_for_process_exit(parent_pid);
        wait_for_process_exit(child_pid);
    }

    async fn wait_for_file(path: &std::path::Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::fs::read_to_string(path)
                .ok()
                .and_then(|contents| parse_process_ids(&contents))
                .is_some()
            {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "process tree did not record its child PID");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn read_process_ids(path: &std::path::Path) -> (u32, u32) {
        let contents = std::fs::read_to_string(path).expect("process IDs were recorded");
        parse_process_ids(&contents).unwrap_or_else(|| panic!("process ID pair is complete: {contents:?}"))
    }

    fn parse_process_ids(contents: &str) -> Option<(u32, u32)> {
        let contents = contents.strip_suffix("\r\n").or_else(|| contents.strip_suffix('\n'))?;
        let (parent, child) = contents.split_once(' ')?;
        Some((parent.parse().ok()?, child.parse().ok()?))
    }

    #[cfg(windows)]
    fn process_tree_command(pid_path: &std::path::Path) -> offspring::Command {
        let path = pid_path.to_string_lossy().replace('\'', "''");
        let temporary_path = format!("{path}.tmp");
        let script = format!(
            "$p = Start-Process -PassThru -NoNewWindow pwsh -ArgumentList '-NoProfile','-Command','Start-Sleep 60'; Set-Content -LiteralPath '{temporary_path}' -Value \"$PID $($p.Id)\"; Move-Item -LiteralPath '{temporary_path}' -Destination '{path}'; Start-Sleep 60"
        );
        offspring::Command::new("pwsh").args(["-NoProfile", "-Command", &script])
    }

    #[cfg(unix)]
    fn process_tree_command(pid_path: &std::path::Path) -> offspring::Command {
        offspring::Command::new("sh").args([
            "-c",
            "sleep 60 & printf '%s %s\\n' $$ $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
            "_",
            pid_path.to_str().expect("process-tree PID path is UTF-8"),
        ])
    }

    #[cfg(windows)]
    fn wait_for_process_exit(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .expect("Windows task list runs");
            if !String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "child process {pid} remains alive");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn wait_for_process_exit(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .expect("kill process probe runs");
            if !status.success() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "child process {pid} remains alive");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
