// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;

use command_group::{CommandGroup as _, GroupChild};
use ohno::{IntoAppError, app_err};
use tokio::time::Instant;

/// Runs one process group with bounded, concurrently drained output.
pub(crate) async fn run(
    mut command: Command,
    operation: &'static str,
    output_limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ohno::AppError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.group_spawn().into_app_err_with(|| format!("starting {operation}"))?;
    let stdout = child
        .inner()
        .stdout
        .take()
        .ok_or_else(|| app_err!("{operation} did not provide a stdout pipe"))?;
    let stderr = child
        .inner()
        .stderr
        .take()
        .ok_or_else(|| app_err!("{operation} did not provide a stderr pipe"))?;
    let (stdout_sender, stdout_receiver) = tokio::sync::oneshot::channel();
    let (stderr_sender, stderr_receiver) = tokio::sync::oneshot::channel();
    _ = thread::spawn(move || _ = stdout_sender.send(drain_bounded(stdout, output_limit)));
    _ = thread::spawn(move || _ = stderr_sender.send(drain_bounded(stderr, output_limit)));
    let mut guard = ProcessGuard { child: Some(child) };

    let status = loop {
        if let Some(status) = guard
            .child
            .as_mut()
            .ok_or_else(|| app_err!("{operation} process guard lost its child"))?
            .try_wait()
            .into_app_err_with(|| format!("checking {operation} process status"))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(app_err!("{operation} timed out"));
        }
        tokio::time::sleep_until((Instant::now() + core::time::Duration::from_millis(10)).min(deadline)).await;
    };

    let outputs = tokio::time::timeout_at(deadline, async {
        let stdout = stdout_receiver
            .await
            .map_err(|_closed| app_err!("{operation} stdout reader stopped unexpectedly"))?
            .into_app_err_with(|| format!("reading {operation} stdout"))?;
        let stderr = stderr_receiver
            .await
            .map_err(|_closed| app_err!("{operation} stderr reader stopped unexpectedly"))?
            .into_app_err_with(|| format!("reading {operation} stderr"))?;
        Ok::<_, ohno::AppError>((stdout, stderr))
    })
    .await
    .map_err(|_elapsed| app_err!("{operation} timed out"))??;
    guard.child = None;
    let (stdout, stderr) = outputs;
    finish_output(status, stdout, &stderr, output_limit, operation)
}

fn drain_bounded(mut reader: impl Read + Send, limit: usize) -> Result<Vec<u8>, std::io::Error> {
    let cap = limit.saturating_add(1);
    let mut output = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(output);
        }
        let retained = cap.saturating_sub(output.len()).min(read);
        output.extend_from_slice(&buffer[..retained]);
    }
}

fn finish_output(
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: &[u8],
    output_limit: usize,
    operation: &str,
) -> Result<Vec<u8>, ohno::AppError> {
    if stdout.len() > output_limit || stderr.len() > output_limit {
        return Err(app_err!("{operation} output exceeded its size limit"));
    }
    if !status.success() {
        return Err(app_err!("{operation} failed: {}", String::from_utf8_lossy(stderr).trim()));
    }
    Ok(stdout)
}

/// Kills the complete process group unless the operation has already completed.
struct ProcessGuard {
    child: Option<GroupChild>,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            _ = child.kill();
            _ = child.wait();
        }
    }
}
