use std::process::{Output, Stdio};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::debug;

/// Execute a command and return its output.
/// All system commands go through here for logging and future testability.
pub async fn run(program: &str, args: &[&str]) -> std::io::Result<Output> {
    debug!("exec: {} {}", program, args.join(" "));
    timed(program, Command::new(program).args(args).output()).await
}

/// Record the command as a diagnostics stage, like `nasty_common::cmd` does.
async fn timed(
    program: &str,
    output: impl std::future::Future<Output = std::io::Result<Output>>,
) -> std::io::Result<Output> {
    let mut timing =
        nasty_common::diagnostics::Stage::new(nasty_common::diagnostics::command_stage(program));
    let result = output.await;
    timing.finish(result.as_ref().is_ok_and(|o| o.status.success()));
    result
}

/// Execute a command that must never wait on a password prompt, killing it
/// after `limit`.
///
/// stdin is an empty pipe, closed straight away, never `/dev/null`:
/// bcachefs-tools 1.40 treats stdin on `/dev/null` as "started by init, an
/// agent may be listening" and asks through `systemd-ask-password` with no
/// timeout, so a locked encrypted superblock blocks `show-super` forever
/// (#1134). On a pipe it reads end of file and fails at once instead
/// ("no passphrase read: end of file on stdin"). The timeout is the backstop
/// for anything else that hangs: the child is killed when it runs out.
pub async fn run_no_prompt(
    program: &str,
    args: &[&str],
    limit: std::time::Duration,
) -> std::io::Result<Output> {
    debug!("exec (no prompt): {} {}", program, args.join(" "));
    timed(program, async {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // Close stdin at once: the child sees end of file, not a terminal.
        drop(child.stdin.take());
        match tokio::time::timeout(limit, child.wait_with_output()).await {
            Ok(output) => output,
            // Dropping the wait future drops the child, and kill_on_drop kills it.
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{program} did not finish within {}s", limit.as_secs()),
            )),
        }
    })
    .await
}

/// [`run_no_prompt`], returning stdout on success or the error text on failure.
pub async fn run_ok_no_prompt(
    program: &str,
    args: &[&str],
    limit: std::time::Duration,
) -> Result<String, String> {
    let output = run_no_prompt(program, args, limit)
        .await
        .map_err(|e| format!("failed to run {program}: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} exited with {}: {stderr}", output.status))
    }
}

/// Execute a CPU/IO-heavy command below control-plane priority.
pub async fn run_bulk(program: &str, args: &[&str]) -> std::io::Result<Output> {
    debug!("exec (bulk): {} {}", program, args.join(" "));
    timed(
        program,
        nasty_common::priority::bulk_command(program)
            .args(args)
            .output(),
    )
    .await
}

/// Execute a command with data piped to stdin.
pub async fn run_stdin(program: &str, args: &[&str], stdin_data: &[u8]) -> std::io::Result<Output> {
    debug!("exec (stdin): {} {}", program, args.join(" "));
    timed(program, async {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_data).await?;
            // Drop to close stdin so the process can proceed
        }

        child.wait_with_output().await
    })
    .await
}

/// Execute a command with stdin, returning stdout on success or stderr on failure.
pub async fn run_ok_stdin(
    program: &str,
    args: &[&str],
    stdin_data: &[u8],
) -> Result<String, String> {
    let output = run_stdin(program, args, stdin_data)
        .await
        .map_err(|e| format!("failed to execute {program}: {e}"))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} exited with {}: {stderr}", output.status))
    }
}

/// Execute a command, returning stdout as String on success or an error message on failure.
pub async fn run_ok(program: &str, args: &[&str]) -> Result<String, String> {
    let output = run(program, args)
        .await
        .map_err(|e| format!("failed to execute {program}: {e}"))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} exited with {}: {stderr}", output.status))
    }
}

/// Execute a bulk command, returning stdout on success or stderr on failure.
pub async fn run_ok_bulk(program: &str, args: &[&str]) -> Result<String, String> {
    let output = run_bulk(program, args)
        .await
        .map_err(|e| format!("failed to execute {program}: {e}"))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} exited with {}: {stderr}", output.status))
    }
}

#[cfg(test)]
mod tests {
    use nasty_common::diagnostics;

    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn no_prompt_gives_an_empty_pipe_not_dev_null() {
        // bcachefs asks through systemd-ask-password when stdin is a
        // terminal or /dev/null (#1134); it must see a pipe at end of file.
        let out = super::run_no_prompt(
            "sh",
            &["-c", "test -p /dev/stdin && echo pipe; cat; echo eof"],
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "pipe\neof\n");
    }

    #[tokio::test]
    async fn no_prompt_kills_a_command_that_runs_out_of_time() {
        let started = Instant::now();
        let err = super::run_no_prompt("sleep", &["30"], Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn run_ok_no_prompt_reports_stderr_on_failure() {
        let err = super::run_ok_no_prompt(
            "sh",
            &["-c", "echo nope >&2; exit 3"],
            Duration::from_secs(10),
        )
        .await
        .unwrap_err();
        assert!(err.contains("nope"), "{err}");
    }

    #[tokio::test]
    async fn commands_are_timed_during_detailed_capture() {
        diagnostics::detailed(true);
        let sequence = diagnostics::next_sequence();
        diagnostics::REQUEST
            .scope((sequence, "fs.list"), async {
                super::run("true", &[]).await.unwrap();
            })
            .await;
        diagnostics::detailed(false);
        assert!(
            diagnostics::snapshot()
                .0
                .iter()
                .any(|t| t.sequence == sequence && t.stage == "command.other" && t.outcome == "ok")
        );
    }
}
