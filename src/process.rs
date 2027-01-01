//! Bounded POSIX child-process supervision and typed timeout classification.

use anyhow::{Context, Result};
use std::{
    io::{ErrorKind, Read, Write},
    os::fd::AsRawFd,
    process::{Child, ExitStatus},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Typed timeout error so callers can classify timeouts via [`is_timeout_error`]
/// instead of fragile string matching on formatted error chains.
#[derive(Debug)]
pub(crate) struct TimeoutError(pub(crate) String);

impl std::fmt::Display for TimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimeoutError {}

pub(crate) fn timeout_error(message: impl Into<String>) -> anyhow::Error {
    TimeoutError(message.into()).into()
}

pub(crate) fn is_timeout_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<TimeoutError>()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| matches!(io.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock))
    })
}

/// Convert an absolute `Instant` deadline into Unix epoch milliseconds for `TB_DEADLINE_EPOCH_MS`.
pub(crate) fn deadline_epoch_ms(deadline: Instant) -> u64 {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let target = SystemTime::now() + remaining;
    target
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub(crate) struct ChildOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdin_error: Option<std::io::Error>,
}

pub(crate) enum ChildWaitError {
    TimedOut,
    Io(anyhow::Error),
}

pub(crate) fn kill_process_group(pgid: Option<libc::pid_t>) {
    if let Some(pgid) = pgid.filter(|&pgid| pgid > 0) {
        // SAFETY: child was spawned in its own process group (`process_group(0)`),
        // and `pgid > 0` ensures `-pgid` only targets that process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

pub(crate) fn terminate_process_group(child: &mut Child, pgid: Option<libc::pid_t>) {
    kill_process_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
}

fn set_nonblocking(fd: libc::c_int) -> Result<()> {
    // SAFETY: `fd` is a valid open pipe file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("fcntl(F_GETFL) on child pipe");
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error()).context("fcntl(F_SETFL, O_NONBLOCK)");
    }
    Ok(())
}

/// Drive a child's piped stdin/stdout/stderr to completion using non-blocking `poll(2)` under a
/// single absolute deadline. Never spawns blocking `read_to_end` threads or calls `join()`, so
/// even a detached `setsid()` descendant holding stdout/stderr open cannot block timeout return.
pub(crate) fn run_child_with_deadline(
    child: &mut Child,
    pgid: Option<libc::pid_t>,
    stdin_payload: Option<&[u8]>,
    deadline: Instant,
) -> std::result::Result<ChildOutput, ChildWaitError> {
    let mut stdin_pipe = match stdin_payload {
        Some(payload) if !payload.is_empty() => child.stdin.take(),
        _ => {
            drop(child.stdin.take());
            None
        }
    };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    if let Some(ref pipe) = stdin_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }
    if let Some(ref pipe) = stdout_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }
    if let Some(ref pipe) = stderr_pipe
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        terminate_process_group(child, pgid);
        return Err(ChildWaitError::Io(err));
    }

    let payload = stdin_payload.unwrap_or(&[]);
    let mut stdin_written = 0usize;
    let mut stdin_error: Option<std::io::Error> = None;
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut child_status: Option<ExitStatus> = None;
    let mut chunk = [0u8; 8192];

    loop {
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => child_status = Some(status),
                Ok(None) => {}
                Err(err) => {
                    drop(stdin_pipe);
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    terminate_process_group(child, pgid);
                    return Err(ChildWaitError::Io(err.into()));
                }
            }
        }

        if let Some(status) = child_status
            && stdout_pipe.is_none()
            && stderr_pipe.is_none()
        {
            drop(stdin_pipe);
            return Ok(ChildOutput {
                status,
                stdout: stdout_buf,
                stderr: stderr_buf,
                stdin_error,
            });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(stdin_pipe);
            drop(stdout_pipe);
            drop(stderr_pipe);
            if child_status.is_none() {
                terminate_process_group(child, pgid);
            } else {
                kill_process_group(pgid);
            }
            return Err(ChildWaitError::TimedOut);
        }

        let mut fds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let mut count = 0usize;
        let stdin_slot = if let Some(ref pipe) = stdin_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };
        let stdout_slot = if let Some(ref pipe) = stdout_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };
        let stderr_slot = if let Some(ref pipe) = stderr_pipe {
            fds[count] = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let idx = count;
            count += 1;
            Some(idx)
        } else {
            None
        };

        if count == 0 {
            thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }

        let poll_ms = remaining
            .min(Duration::from_millis(25))
            .as_millis()
            .clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `fds[..count]` holds valid open file descriptors with `count <= 3`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, poll_ms) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            drop(stdin_pipe);
            drop(stdout_pipe);
            drop(stderr_pipe);
            if child_status.is_none() {
                terminate_process_group(child, pgid);
            } else {
                kill_process_group(pgid);
            }
            return Err(ChildWaitError::Io(err.into()));
        }
        if ready == 0 {
            continue;
        }

        if let Some(idx) = stdin_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stdin_pipe.as_mut()
        {
            let mut close_stdin = false;
            loop {
                if stdin_written >= payload.len() {
                    close_stdin = true;
                    break;
                }
                match pipe.write(&payload[stdin_written..]) {
                    Ok(0) => {
                        stdin_error = Some(std::io::Error::new(
                            ErrorKind::WriteZero,
                            "short write to child stdin",
                        ));
                        close_stdin = true;
                        break;
                    }
                    Ok(n) => stdin_written += n,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) => {
                        stdin_error = Some(err);
                        close_stdin = true;
                        break;
                    }
                }
            }
            if close_stdin
                || (fds[idx].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                    && stdin_written >= payload.len())
            {
                stdin_pipe = None;
            }
        }

        if let Some(idx) = stdout_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stdout_pipe.as_mut()
        {
            let mut close_stdout = false;
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => {
                        close_stdout = true;
                        break;
                    }
                    Ok(n) => stdout_buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        close_stdout = true;
                        break;
                    }
                }
            }
            if close_stdout || (fds[idx].revents & libc::POLLNVAL) != 0 {
                stdout_pipe = None;
            }
        }

        if let Some(idx) = stderr_slot
            && fds[idx].revents != 0
            && let Some(pipe) = stderr_pipe.as_mut()
        {
            let mut close_stderr = false;
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => {
                        close_stderr = true;
                        break;
                    }
                    Ok(n) => stderr_buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        close_stderr = true;
                        break;
                    }
                }
            }
            if close_stderr || (fds[idx].revents & libc::POLLNVAL) != 0 {
                stderr_pipe = None;
            }
        }
    }
}
