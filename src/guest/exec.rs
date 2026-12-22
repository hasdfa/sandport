use super::Operation;
use crate::{Result, err};
use rustix::process::{self, Pid, Signal};
use serde_json::{Value, json};
use std::{env, fs, io, os::unix::fs::MetadataExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

const OUTPUT_LIMIT: usize = 1 << 20;

async fn capture(mut pipe: impl AsyncRead + Unpin, output: &mut Vec<u8>) -> io::Result<()> {
    (&mut pipe)
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(output)
        .await?;
    if output.len() > OUTPUT_LIMIT {
        tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    }
    Ok(())
}

pub(crate) fn is_helper(program: &str) -> bool {
    let path = Path::new(program);
    let target = if program.contains('/') {
        path.to_owned()
    } else {
        let paths = env::var_os("PATH").unwrap_or_default();
        let Some(file) = env::split_paths(&paths)
            .map(|p| p.join(program))
            .find(|p| p.is_file())
        else {
            return false;
        };
        file
    };
    matches!((fs::metadata(target), fs::metadata("/proc/self/exe")),
        (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

pub(super) async fn run(req: &Operation) -> Result<Value> {
    let Some((program, args)) = req.cmd.split_first() else {
        return Err(err(400, "invalid_command", "Missing command"));
    };
    if is_helper(program) {
        return Err(err(
            400,
            "invalid_command",
            "Cannot execute the guest helper",
        ));
    }

    let mut command = Command::new(program);
    for (name, value) in &req.env_delta {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // SAFETY: the child performs only the parent-death prctl syscall before exec.
    unsafe {
        command.pre_exec(|| {
            process::set_parent_process_death_signal(Some(Signal::KILL))?;
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| err(400, "exec_failed", &e.to_string()))?;
    let group = Pid::from_raw(child.id().unwrap() as i32).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let out = child.stdout.take().unwrap();
    let errors = child.stderr.take().unwrap();
    let mut timed_out = false;
    let exit_code;
    {
        let streams =
            async { tokio::try_join!(capture(out, &mut stdout), capture(errors, &mut stderr)) };
        tokio::pin!(streams);
        let deadline = Duration::from_millis(req.timeout_ms.clamp(100, 300_000));
        let wait = async {
            let status = timeout(deadline, child.wait()).await;
            // A background child can keep the pipes open after the command exits.
            let _ = process::kill_process_group(group, Signal::KILL);
            match status {
                Ok(status) => Ok::<_, io::Error>(status?.code().unwrap_or(-1)),
                Err(_) => {
                    timed_out = true;
                    child.wait().await?;
                    Ok(124)
                }
            }
        };
        tokio::pin!(wait);
        tokio::select! {
            status = &mut wait => {
                exit_code = status?;
                if let Ok(result) = timeout(Duration::from_millis(100), streams).await {
                    result?;
                }
            }
            result = &mut streams => {
                exit_code = wait.await?;
                result?;
            }
        }
    }
    if stdout.len() > OUTPUT_LIMIT || stderr.len() > OUTPUT_LIMIT {
        return Err(err(
            413,
            "output_too_large",
            "Command output exceeded 1 MiB per stream",
        ));
    }
    let mut result = json!({
        "ok": !timed_out, "exit_code": exit_code,
        "stdout":String::from_utf8_lossy(&stdout), "stderr":String::from_utf8_lossy(&stderr),
    });
    if timed_out {
        result["timed_out"] = true.into();
        result["error"] = "command timed out".into();
    }
    Ok(json!({"Status":200, "Body":{"result":result}, "Data":null, "Total":0}))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn shell(cmd: &str, timeout_ms: u64) -> Result<Value> {
        run(&Operation {
            op: "exec".into(),
            cmd: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
            timeout_ms,
            ..Default::default()
        })
        .await
    }

    #[tokio::test]
    async fn command_reports_both_streams_and_failure() {
        let reply = shell("printf hello; printf warning >&2; exit 7", 5000)
            .await
            .unwrap();
        assert_eq!(
            reply["Body"]["result"],
            json!({
                "stdout":"hello", "stderr":"warning", "exit_code":7, "ok":true
            })
        );
        assert!(is_helper("/proc/self/exe"));
    }

    #[tokio::test]
    async fn enforces_deadline_and_stream_limit() {
        let result = shell("sleep 15 & wait", 100).await.unwrap();
        assert_eq!(result["Body"]["result"]["exit_code"], 124);
        assert_eq!(result["Body"]["result"]["timed_out"], true);
        assert_eq!(
            shell("head -c 1048577 /dev/zero >&2", 5000)
                .await
                .unwrap_err()
                .status,
            413
        );
    }
}
