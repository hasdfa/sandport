use super::Server;
use axum::http::Request;
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::{
    fs,
    net::{TcpStream, ToSocketAddrs},
    panic::AssertUnwindSafe,
    path::Path,
    process::{Command, Output},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

#[tokio::test]
#[ignore = "requires Docker with runsc and python:3.13-alpine"]
async fn optional_runtime_gvisor() {
    verify("gvisor", "runsc").await;
}

#[tokio::test]
#[ignore = "requires Docker with Kata, KVM and python:3.13-alpine"]
async fn optional_runtime_kata() {
    verify("kata", "io.containerd.kata.v2").await;
}

fn text(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn docker(args: &[&str]) -> String {
    text(Command::new("docker").args(args).output().unwrap())
}

async fn exec(s: &Server, path: &str, cmd: Value) -> Value {
    s.api(
        "POST",
        &format!("{path}/exec"),
        &json!({"cmd":cmd,"timeout_ms":7000}).to_string(),
        200,
    )
    .await["result"]
        .clone()
}

async fn successful(s: &Server, path: &str, cmd: Value) -> String {
    let result = exec(s, path, cmd).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    result["stdout"].as_str().unwrap().trim().to_owned()
}

async fn sandbox(s: &Server, body: Value, check: impl AsyncFnOnce(&str, &Value)) {
    let row = s.api("POST", "", &body.to_string(), 201).await;
    let id = row["id"].as_str().unwrap();
    let result = AssertUnwindSafe(check(id, &row)).catch_unwind().await;
    s.api("DELETE", &format!("/{id}"), "", 200).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn http_preview(s: &Server, path: &str) {
    let p = s.api("POST", &format!("{path}/processes"), &json!({
        "cmd": ["python", "-m", "http.server", "8080", "--bind", "0.0.0.0", "--directory", "/workspace"]
    }).to_string(), 201).await;
    let health = format!("{path}/processes/{}/logs", p["handle"].as_str().unwrap());
    let preview = s
        .api("POST", &format!("{path}/expose"), r#"{"port":8080}"#, 200)
        .await;
    assert_eq!(preview["public"], false);
    let (friendly, token) = preview["url"].as_str().unwrap().split_once('?').unwrap();
    let route = format!("{friendly}/marker");
    assert_eq!(s.send(Request::get(&route), "").await.status(), 403);
    let signed = format!("{route}?{token}");
    timeout(Duration::from_secs(12), async {
        loop {
            let response = s.send(Request::get(&signed), "").await;
            if response.status() == 200 {
                assert_eq!(response.body().as_ref(), b"persistent bytes");
                break;
            }
            assert_eq!(response.status(), 502, "{:?}", response.body());
            let logs = s.api("GET", &health, "", 200).await;
            assert_eq!(logs["running"], true, "{logs}");
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("private preview did not reach the guest");
}

async fn verify_limits(s: &Server, path: &str, backend: &str, container_id: &str) {
    if backend == "kata" {
        successful(s, path, json!(["python", "-c", r#"
from pathlib import Path
root = Path("/sys/fs/cgroup")
group = next(line[4:] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::/"))
cpu, memory = [], []
for directory in [root / group, *(root / group).parents]:
    if directory != root and root not in directory.parents:
        break
    if (directory / "cpu.max").is_file():
        cpu.append((directory / "cpu.max").read_text().split())
    if (directory / "memory.max").is_file():
        memory.append((directory / "memory.max").read_text().strip())
assert any(quota == period for quota, period in cpu), (group, cpu)
assert "268435456" in memory, (group, memory)
"#])).await;
        return;
    }
    let processes = text(
        Command::new("ps")
            .args(["-ww", "-eo", "pid=,args="])
            .output()
            .unwrap(),
    );
    let pid = processes
        .lines()
        .find_map(|line| {
            let (pid, args) = line.trim().split_once(char::is_whitespace)?;
            (args.trim_start().starts_with("runsc-sandbox ") && args.ends_with(container_id))
                .then_some(pid)
        })
        .unwrap_or_else(|| panic!("runsc sentry missing for {container_id}"));
    let cgroups = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let group = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .unwrap();
    let root = Path::new("/sys/fs/cgroup");
    let dir = root.join(group);
    let mut cpu = false;
    let mut memory = false;
    for dir in dir.ancestors().take_while(|dir| dir.starts_with(root)) {
        if let Ok(limit) = fs::read_to_string(dir.join("cpu.max"))
            && let Some((quota, period)) = limit.trim().split_once(' ')
        {
            cpu |= quota == period;
        }
        if let Ok(limit) = fs::read_to_string(dir.join("memory.max")) {
            memory |= limit.trim() == "268435456";
        }
    }
    assert!(
        cpu && memory,
        "runsc cgroup {group}: CPU quota present={cpu}, memory limit present={memory}"
    );
}

async fn verify(backend: &str, runtime: &str) {
    let host = "api.github.com";
    let endpoint = (host, 443)
        .to_socket_addrs()
        .unwrap()
        .find(|addr| {
            addr.is_ipv4() && TcpStream::connect_timeout(addr, Duration::from_secs(3)).is_ok()
        })
        .expect("runner must reach the outbound probe by IP");
    let ip = endpoint.ip();
    let connect = format!("socket.create_connection(('{ip}', 443), 3).close()");
    let resolve = format!("assert socket.getaddrinfo('{host}', 443, socket.AF_INET)");
    let network_probe = |script: &str| {
        json!([
            "python",
            "-c",
            format!(
                "import socket\ntry:\n    {script}\nexcept OSError as error:\n    print('network unavailable:', error)\nelse:\n    print('network available')"
            )
        ])
    };
    let dir = TempDir::new().unwrap();
    let server = Server::start_with(&dir, backend, |c| {
        c.args(["--image", "python:3.13-alpine"]);
    })
    .await;
    let volumes = server.base.replace("/sandboxes", "/volumes");
    for name in ["persistent", "subfolders"] {
        let response = server
            .send(
                Request::post(&volumes).header("authorization", format!("Bearer {}", server.key)),
                json!({"name":name}).to_string(),
            )
            .await;
        assert_eq!(response.status(), 201, "{:?}", response.body());
    }
    let body = json!({"type":"persistent","cpu":1,"ram_mb":256,
        "volumes": {"/workspace":{"volume":"persistent"}, "/sub":{"volume":"subfolders","subdir":"/nested"}}});
    sandbox(&server, body, async |id, row| {
        assert_eq!(row["runtime"], backend);
        let name = format!("sandport-{id}");
        let path = format!("/{id}");
        let format =
            "{{.HostConfig.Runtime}} {{.HostConfig.NanoCpus}} {{.HostConfig.Memory}} {{.Id}}";
        let inspection = docker(&["inspect", "--format", format, &name]);
        let container_id = inspection
            .strip_prefix(&format!("{runtime} 1000000000 268435456 "))
            .unwrap_or_else(|| panic!("wrong runtime or Docker limits: {inspection}"));
        assert_eq!(
            docker(&[
                "network",
                "inspect",
                "--format",
                "{{.Driver}} {{.Internal}}",
                &name
            ]),
            "bridge true"
        );

        let kernel = successful(&server, &path, json!(["uname", "-r"])).await;
        let host_kernel = rustix::system::uname();
        assert_ne!(kernel, host_kernel.release().to_str().unwrap());
        verify_limits(&server, &path, backend, container_id).await;
        println!(
            "{backend}: guest kernel {kernel}; host kernel {}",
            host_kernel.release().to_string_lossy()
        );

        let file = format!("{path}/files?path=/workspace/marker");
        let put = server
            .send(
                server.request(
                    "PUT",
                    &format!("{path}/files/atomic?path=/workspace/marker"),
                ),
                "persistent bytes",
            )
            .await;
        assert_eq!(put.status(), 200, "{:?}", put.body());
        assert_eq!(
            successful(
                &server,
                &path,
                json!("cat /workspace/marker; printf subfolder > /sub/marker")
            )
            .await,
            "persistent bytes"
        );
        assert_eq!(
            server.api("POST", &format!("{path}/stop"), "", 200).await["state"],
            "stopped"
        );
        assert_eq!(
            server.api("POST", &format!("{path}/start"), "", 200).await["state"],
            "running"
        );
        let got = server.send(server.request("GET", &file), "").await;
        assert_eq!(got.status(), 200);
        assert_eq!(got.body().as_ref(), b"persistent bytes");
        let sub = server
            .send(
                Request::get(format!(
                    "{volumes}/subfolders/files/content?path=/nested/marker"
                ))
                .header("authorization", format!("Bearer {}", server.key)),
                "",
            )
            .await;
        assert_eq!(sub.status(), 200, "{:?}", sub.body());
        assert_eq!(sub.body().as_ref(), b"subfolder");
        http_preview(&server, &path).await;
        for script in [&connect, &resolve] {
            let result = exec(&server, &path, network_probe(script)).await;
            assert!(
                result["timed_out"] == true
                    || (result["exit_code"] == 0
                        && result["stdout"]
                            .as_str()
                            .unwrap()
                            .starts_with("network unavailable:")),
                "offline sandbox reached the Internet or the test failed to run: {result}"
            );
        }
    })
    .await;
    for name in ["persistent", "subfolders"] {
        let response = server
            .send(
                Request::delete(format!("{volumes}/{name}"))
                    .header("authorization", format!("Bearer {}", server.key)),
                "",
            )
            .await;
        assert_eq!(response.status(), 204, "{:?}", response.body());
    }
    drop(server);
    let online = Server::start_with(&dir, backend, |c| {
        c.args(["--image", "python:3.13-alpine", "--internet"]);
    })
    .await;
    sandbox(&online, json!({"cpu":1,"ram_mb":256}), async |id, _| {
        let name = format!("sandport-{id}");
        let path = format!("/{id}");
        assert_eq!(
            docker(&[
                "network",
                "inspect",
                "--format",
                "{{.Driver}} {{.Internal}}",
                &name
            ]),
            "bridge false"
        );
        assert_eq!(
            docker(&["inspect", "--format", "{{.HostConfig.NetworkMode}}", &name]),
            name
        );
        for (name, script) in [("outbound TCP", &connect), ("DNS", &resolve)] {
            let result = exec(&online, &path, network_probe(script)).await;
            assert_eq!(result["exit_code"], 0, "{name}: {result}");
            assert_eq!(result["stdout"], "network available\n", "{name}: {result}");
        }
    })
    .await;
    assert_eq!(online.api("GET", "", "", 200).await, json!([]));
}
