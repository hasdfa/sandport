use super::{
    Server,
    backends::{
        IMAGE_CAP_MASK, NO_CAPS, PROFILE_STATUS, assert_profile, verify_root_work, with_test_image,
    },
};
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

const IMAGE: &str =
    "python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e";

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

async fn verify_profile(s: &Server, path: &str, backend: &str, template: &str, expected: &str) {
    let result = exec(s, path, json!(PROFILE_STATUS)).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    let status = result["stdout"].as_str().unwrap();
    println!("{backend} {template} profile:\n{status}");
    assert_profile(status, expected, expected, "1");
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
        let pids = successful(s, path, json!(["python", "-c", r#"
from pathlib import Path
root = Path("/sys/fs/cgroup")
group = next(line[4:] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::/"))
cpu, memory, pids = [], [], []
for directory in [root / group, *(root / group).parents]:
    if directory != root and root not in directory.parents:
        break
    if (directory / "cpu.max").is_file():
        cpu.append((directory / "cpu.max").read_text().split())
    if (directory / "memory.max").is_file():
        memory.append((directory / "memory.max").read_text().strip())
    pids_max = directory / "pids.max"
    if pids_max.is_file():
        pids.append(f"{pids_max}={pids_max.read_text().strip()}")
assert any(quota == period for quota, period in cpu), (group, cpu)
assert "268435456" in memory, (group, memory)
print(", ".join(pids) if pids else "unavailable")
"#])).await;
        println!("Kata guest pids.max: {pids}");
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

async fn verify_runtime(s: &Server, backend: &str, runtime: &str, id: &str) {
    let name = format!("sandport-{id}");
    let path = format!("/{id}");
    let format = "{{.HostConfig.Runtime}} {{.HostConfig.NanoCpus}} {{.HostConfig.Memory}} {{.Id}}";
    let inspection = docker(&["inspect", "--format", format, &name]);
    let container_id = inspection
        .strip_prefix(&format!("{runtime} 1000000000 268435456 "))
        .unwrap_or_else(|| panic!("wrong runtime or Docker limits: {inspection}"));
    let kernel = successful(s, &path, json!(["uname", "-r"])).await;
    let host_kernel = rustix::system::uname();
    assert_ne!(kernel, host_kernel.release().to_str().unwrap());
    verify_limits(s, &path, backend, container_id).await;
    println!(
        "{backend}: guest kernel {kernel}; host kernel {}",
        host_kernel.release().to_string_lossy()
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
        c.args(["--image", IMAGE]);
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
        verify_runtime(&server, backend, runtime, id).await;
        verify_profile(&server, &path, backend, "default", NO_CAPS).await;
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
        assert_eq!(
            docker(&["inspect", "--format", "{{.HostConfig.NetworkMode}}", &name]),
            name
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
        let result = exec(&server, &path, network_probe(&connect)).await;
        assert_eq!(result["exit_code"], 0, "{result}");
        assert!(
            result["stdout"]
                .as_str()
                .unwrap()
                .starts_with("network unavailable:"),
            "offline TCP probe: {result}"
        );
        let result = exec(
            &server,
            &path,
            json!(["nslookup", "-type=A", "-timeout=1", "-retry=1", host]),
        )
        .await;
        assert_eq!(result["exit_code"], 1, "offline DNS probe: {result}");
        let output = format!(
            "{}{}",
            result["stdout"].as_str().unwrap(),
            result["stderr"].as_str().unwrap()
        );
        assert!(
            [
                "no servers could be reached",
                "SERVFAIL",
                "REFUSED",
                "Network is unreachable",
                "Connection refused"
            ]
            .iter()
            .any(|message| output.contains(message)),
            "offline DNS probe: {result}"
        );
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
        c.args(["--image", IMAGE, "--internet"]);
    })
    .await;
    sandbox(&online, json!({"cpu":1,"ram_mb":256}), async |id, row| {
        assert_eq!(row["runtime"], backend);
        verify_runtime(&online, backend, runtime, id).await;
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
            let mut result = exec(&online, &path, network_probe(script)).await;
            // The public endpoint can refuse a single connection.
            for _ in 0..4 {
                if result["stdout"] == "network available\n" {
                    break;
                }
                eprintln!("{backend} {name} probe failed, retrying: {result}");
                sleep(Duration::from_secs(1)).await;
                result = exec(&online, &path, network_probe(script)).await;
            }
            assert_eq!(result["exit_code"], 0, "{name}: {result}");
            assert_eq!(result["stdout"], "network available\n", "{name}: {result}");
        }
        assert_eq!(successful(&online, &path, json!("printf '# sandbox resolver changed\\n' > /etc/resolv.conf && cat /etc/resolv.conf")).await, "# sandbox resolver changed");
        sandbox(&online, json!({"cpu":1,"ram_mb":256}), async |fresh, _| {
            let fresh_path = format!("/{fresh}");
            let resolvers = successful(&online, &fresh_path, json!(["cat", "/etc/resolv.conf"])).await;
            assert!(resolvers.starts_with("nameserver ") && !resolvers.contains("# sandbox resolver changed"), "{resolvers}");
            let result = exec(&online, &fresh_path, network_probe(&resolve)).await;
            assert_eq!(result["exit_code"], 0, "{result}");
            assert_eq!(result["stdout"], "network available\n", "fresh sandbox DNS: {result}");
        }).await;
    })
    .await;
    assert_eq!(online.api("GET", "", "", 200).await, json!([]));
    drop(online);

    with_test_image("docker", IMAGE, "", async |image, state| {
        let server = Server::start_with(state, backend, |c| {
            c.args(["--template", "custom", "--image", image]);
        })
        .await;
        sandbox(
            &server,
            json!({"template":"custom", "cpu":1, "ram_mb":256}),
            async |id, row| {
                assert_eq!(row["runtime"], backend);
                verify_runtime(&server, backend, runtime, id).await;
                verify_profile(&server, &format!("/{id}"), backend, "image", IMAGE_CAP_MASK).await;
                verify_root_work(&server, id).await;
            },
        )
        .await;
    })
    .await;
}
