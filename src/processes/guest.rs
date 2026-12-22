use super::{Ack, Control, Event, Launch, Size};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::{
    fs::{OFlags, fcntl_setfl},
    io::{Errno, FdFlags, fcntl_setfd},
    process::{self, Signal},
};
use serde::de::DeserializeOwned;
use std::{
    io::{self, BufRead, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    process::Command,
    sync::mpsc,
    time::{sleep, timeout},
};

type Pipe = AsyncFd<OwnedFd>;

fn pipe(fd: OwnedFd) -> io::Result<Pipe> {
    fcntl_setfl(&fd, OFlags::NONBLOCK)?;
    // SAFETY: AsyncFd takes ownership of an OwnedFd, which keeps this descriptor stable.
    Ok(unsafe { Pipe::register(fd) }?)
}

fn receive<T: DeserializeOwned>() -> io::Result<T> {
    let mut line = Vec::new();
    io::stdin()
        .lock()
        .take(512 << 10)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::other("Incomplete request"));
    }
    Ok(serde_json::from_slice(&line)?)
}

fn send(event: Event) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &event)?;
    out.write_all(b"\n")?;
    out.flush()
}

impl Size {
    fn window(self) -> libc::winsize {
        libc::winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

fn terminal(size: Size, command: &mut Command) -> io::Result<OwnedFd> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two fresh descriptors on success. No name buffer is requested.
    let (master, slave) = unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size.window(),
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    fcntl_setfd(&master, FdFlags::CLOEXEC)?;
    fcntl_setfd(&slave, FdFlags::CLOEXEC)?;
    command
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    Ok(master)
}

async fn pump(pipe: Pipe, stderr: bool) -> io::Result<()> {
    let mut bytes = [0; 8192];
    loop {
        let n = pipe
            .async_io(tokio::io::Interest::READABLE, |fd| {
                match rustix::io::read(fd, &mut bytes[..]) {
                    // Linux PTY masters return EIO once the last slave closes.
                    Err(Errno::IO) => Ok(0),
                    other => Ok(other?),
                }
            })
            .await?;
        if n == 0 {
            return Ok(());
        }
        send(Event::Data {
            stderr,
            bytes: STANDARD.encode(&bytes[..n]),
        })?;
        tokio::task::yield_now().await;
    }
}

async fn write(pipe: &Pipe, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = pipe
            .async_io(tokio::io::Interest::WRITABLE, |fd| {
                Ok(rustix::io::write(fd, bytes)?)
            })
            .await?;
        bytes = &bytes[n..];
    }
    Ok(())
}

fn signal(pid: i32, number: i32, group: bool) -> bool {
    // SAFETY: the target is the child we launched or its own process group.
    unsafe { libc::kill(if group { -pid } else { pid }, number) == 0 }
}

fn eof_char(fd: &Pipe) -> Option<u8> {
    // SAFETY: Linux exposes the slave's terminal settings through its open PTY master.
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd.as_raw_fd(), &mut settings) } != 0 {
        return None;
    }
    let eof = settings.c_cc[libc::VEOF];
    (settings.c_lflag & libc::ICANON != 0 && eof != libc::_POSIX_VDISABLE).then_some(eof)
}

async fn control(pid: i32, stdin: Pipe, pty: bool) -> io::Result<()> {
    let (tx, mut rx) = mpsc::channel(2);
    // A separate reader can block on stdin without keeping the runtime alive after exit.
    std::thread::spawn(move || {
        while let Ok(msg) = receive::<Control>() {
            if tx.blocking_send(msg).is_err() {
                break;
            }
        }
    });
    let mut input = Some(stdin);
    while let Some(msg) = rx.recv().await {
        let ok = match msg {
            Control::Signal { number, group } => signal(pid, number, group),
            Control::Resize(size) => {
                pty && input.as_ref().is_some_and(|fd| {
                    // SAFETY: this is the open master descriptor, and a valid winsize pointer.
                    unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size.window()) == 0 }
                })
            }
            Control::Stdin { data, close } => {
                if let Some(fd) = &input {
                    let mut data = STANDARD.decode(data).map_err(io::Error::other)?;
                    if close && pty {
                        let Some(eof) = eof_char(fd) else {
                            send(Event::Ack(Ack::UnsupportedEof))?;
                            continue;
                        };
                        // The first VEOF can flush an unterminated line. The second delivers EOF.
                        data.extend([eof; 2]);
                    }
                    let ok = matches!(
                        timeout(Duration::from_secs(2), write(fd, &data)).await,
                        Ok(Ok(()))
                    );
                    if close && ok {
                        input = None;
                    }
                    ok
                } else {
                    false
                }
            }
        };
        send(Event::Ack(if ok { Ack::Ok } else { Ack::Failed }))?;
    }
    Ok(())
}

async fn run(launch: Launch) -> io::Result<()> {
    let (program, args) = launch
        .cmd
        .split_first()
        .ok_or_else(|| io::Error::other("Empty command"))?;
    if crate::guest::is_helper(program) {
        return send(Event::Failed);
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(launch.cwd)
        .kill_on_drop(true);
    for (name, value) in launch.env_delta {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let pty = launch.pty;
    let master = if pty {
        command.env("TERM", "xterm-256color");
        Some(terminal(launch.size, &mut command)?)
    } else {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        None
    };
    command.envs(launch.env);
    // SAFETY: the child performs only async-signal-safe syscalls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            process::set_parent_process_death_signal(Some(Signal::KILL))?;
            process::setsid()?;
            if pty && libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let Ok(mut child) = command.spawn() else {
        return send(Event::Failed);
    };
    drop(command);
    let pid = child.id().unwrap() as i32;
    let (stdin, stdout, stderr) = if let Some(master) = master {
        (master.try_clone()?, master, None)
    } else {
        (
            child.stdin.take().unwrap().into_owned_fd()?,
            child.stdout.take().unwrap().into_owned_fd()?,
            Some(child.stderr.take().unwrap().into_owned_fd()?),
        )
    };
    let tty = if pty { Some(stdout.try_clone()?) } else { None };
    let stdout = pipe(stdout)?;
    let stderr = stderr.map(pipe).transpose()?;
    let input = control(pid, pipe(stdin)?, pty);
    let output = async {
        tokio::try_join!(pump(stdout, false), async {
            if let Some(fd) = stderr {
                pump(fd, true).await?;
            }
            Ok(())
        })?;
        io::Result::Ok(())
    };
    tokio::pin!(output);
    let mut drained = false;
    let mut timed_out = false;
    let mut status = None;
    if send(Event::Started(pid)).is_ok() {
        let deadline = sleep(Duration::from_millis(launch.timeout_ms));
        tokio::pin!(input, deadline);
        loop {
            tokio::select! {
                result = child.wait() => {
                    status = Some(result?);
                    break;
                }
                _ = &mut input => break,
                result = &mut output, if !drained => {
                    drained = true;
                    if result.is_err() { break; }
                }
                _ = &mut deadline, if launch.timeout_ms > 0 => {
                    timed_out = true;
                    break;
                }
            }
        }
    }
    if let Some(tty) = tty {
        // SAFETY: this is our terminal. A job-control shell can hand it to another group.
        let foreground = unsafe { libc::tcgetpgrp(tty.as_raw_fd()) };
        if foreground > 1 {
            signal(foreground, libc::SIGKILL, true);
        }
    }
    signal(pid, libc::SIGKILL, true);
    let status = match status {
        Some(status) => status,
        None => child.wait().await?,
    };
    if !drained {
        let _ = timeout(Duration::from_millis(500), output).await;
    }
    send(Event::Exit {
        code: status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or_default()),
        signal: status.signal(),
        timed_out,
    })
}

pub fn serve() -> io::Result<()> {
    let launch = receive()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(launch))
}
