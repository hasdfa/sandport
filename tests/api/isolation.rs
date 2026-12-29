use super::{
    Server,
    backends::{
        IMAGE_CAP_MASK, NO_CAPS, PROFILE_STATUS, assert_profile, verify_root_work, with_test_image,
    },
    cleanup::wait_empty,
    operator::{ready, template, upload},
};
use axum::http::Request;
use flate2::{Compression, write::GzEncoder};
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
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

#[tokio::test]
#[ignore = "requires Docker with runsc, the pinned BuildKit image and Internet access"]
async fn isolated_builds_gvisor() {
    verify_builds("gvisor", "runsc").await;
}

#[tokio::test]
#[ignore = "requires Docker with Kata, KVM, the pinned BuildKit image and Internet access"]
async fn isolated_builds_kata() {
    verify_builds("kata", "io.containerd.kata.v2").await;
}

pub(super) async fn start_build(s: &Server, name: &str, dockerfile: &str, status: u16) -> Value {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    // A path this long needs a PAX or GNU header.
    let long = format!("{}/note", "d".repeat(120));
    for (path, data) in [("Dockerfile", dockerfile), (&long, "context note")] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, path, data.as_bytes()).unwrap();
    }
    let context = upload(s, tar.into_inner().unwrap().finish().unwrap()).await;
    let body = json!({"name":name,"context_s3_key":context,"entrypoint":"/.sandport --idle"});
    template(s, "POST", "/from-build", &body, status).await
}

pub(super) async fn failed(s: &Server, tpl: &Value) -> String {
    let path = format!("/{}", tpl["id"].as_str().unwrap());
    for _ in 0..240 {
        let row = template(s, "GET", &path, &Value::Null, 200).await;
        if row["state"] != "building" {
            assert_eq!(row["state"], "failed", "{row}");
            return row["build_logs"].as_str().unwrap().to_owned();
        }
        sleep(Duration::from_millis(250)).await;
    }
    panic!("build did not fail in time");
}

fn builders() -> String {
    docker(&[
        "ps",
        "-aq",
        "--no-trunc",
        "--filter",
        "label=sandport.build",
    ])
}

fn assert_no_builders() {
    assert_eq!(builders(), "");
    assert_eq!(
        docker(&["network", "ls", "-q", "--filter", "name=sandport-build-"]),
        ""
    );
}

async fn running_builder() -> String {
    for _ in 0..200 {
        let id = builders();
        if !id.is_empty() && docker(&["inspect", "--format", "{{.State.Running}}", &id]) == "true" {
            return id;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no isolated builder started");
}

async fn verify_builds(backend: &str, runtime: &str) {
    let dir = TempDir::new().unwrap();
    let online = |c: &mut Command| {
        c.args(["--image", IMAGE, "--builds", "--internet"]);
        c.args([
            "--max-cpu",
            "2",
            "--max-memory-mb",
            "6144",
            "--build-memory-mb",
            "6144",
        ]);
    };
    let s = Server::start_with(&dir, backend, online).await;
    let dockerfile = format!(
        r#"FROM alpine:3.22
LABEL sandport.id=sbx_other traefik.enable=true
ENV BUILT=yes
RUN uname -r > /kernel && adduser -D app && install -o app -m 4755 /bin/busybox /owned
RUN sleep 3
COPY {}/note /note
ONBUILD RUN touch /triggered
"#,
        "d".repeat(120)
    );
    let base = start_build(&s, "base", &dockerfile, 200).await;
    let builder = running_builder().await;
    assert_eq!(
        docker(&[
            "inspect",
            "--format",
            "{{.HostConfig.Runtime}} {{.HostConfig.Privileged}} {{.HostConfig.ReadonlyRootfs}} {{.HostConfig.LogConfig.Type}} {{.HostConfig.Memory}}",
            &builder
        ]),
        format!("{runtime} false true none {}", 6144u64 << 20)
    );
    // The running build holds the whole reservation.
    start_build(&s, "second", "FROM scratch\n", 409).await;
    s.api("POST", "", r#"{"cpu":1,"ram_mb":256}"#, 409).await;
    ready(&s, &base).await;
    assert_no_builders();
    let tag = |tpl: &Value| {
        format!(
            "sandport-template:{}",
            tpl["id"].as_str().unwrap().trim_start_matches("tpl_")
        )
    };
    let config: Value = serde_json::from_str(&docker(&[
        "image",
        "inspect",
        "--format",
        "{{json .Config}}",
        &tag(&base),
    ]))
    .unwrap();
    assert_eq!(config["Labels"], json!({"sandport.template":base["id"]}));
    assert!(config["OnBuild"].is_null(), "{config}");

    let mut patch = GzEncoder::new(Vec::new(), Compression::fast());
    patch.write_all(b"patched").unwrap();
    let key = upload(&s, patch.finish().unwrap()).await;
    let next = template(
        &s,
        "POST",
        "/from-patch",
        &json!({"name":"patched","source_template_name":"base",
        "files":[{"s3_key":key,"guest_path":"/patch"}]}),
        200,
    )
    .await;
    ready(&s, &next).await;
    sandbox(&s, json!({"template":"patched","cpu":1,"ram_mb":256}), async |id, _| {
        let format = "{{.HostConfig.Runtime}}";
            assert_eq!(docker(&["inspect", "--format", format, &format!("sandport-{id}")]), runtime);
        let path = format!("/{id}");
        let output = successful(&s, &path, json!(
            "cat /note /patch; echo; test ! -e /triggered; stat -c '%U %a' /owned; echo $BUILT; cat /kernel"
        )).await;
        let kernel = output.strip_prefix("context notepatched\napp 4755\nyes\n")
            .unwrap_or_else(|| panic!("{output}"));
        assert_ne!(kernel, rustix::system::uname().release().to_str().unwrap());
        assert_eq!(kernel, successful(&s, &path, json!(["uname", "-r"])).await);
        println!("{backend} build kernel: {kernel}");
    }).await;

    // /lib is a link to usr/lib here. The check on layer paths must accept what BuildKit exports.
    let linked = format!(
        "FROM debian:12-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c\nRUN test -L /lib && mkdir /lib/made && echo made > /lib/made/file\nCOPY {}/note /lib/note\n",
        "d".repeat(120)
    );
    let linked = start_build(&s, "linked", &linked, 200).await;
    ready(&s, &linked).await;
    sandbox(
        &s,
        json!({"template":"linked","cpu":1,"ram_mb":256}),
        async |id, _| {
            let cmd = json!("cat /usr/lib/made/file /usr/lib/note");
            let output = successful(&s, &format!("/{id}"), cmd).await;
            assert_eq!(output, "made\ncontext note");
        },
    )
    .await;

    let broken = "FROM alpine:3.22\nRUN echo to-stdout; echo to-stderr >&2; exit 7\n";
    let broken = start_build(&s, "broken", broken, 200).await;
    let log = failed(&s, &broken).await;
    println!("{backend} failed build:\n{log}");
    assert!(log.starts_with("[build failed] Isolated build failed."));
    for line in [" to-stdout\n", " to-stderr\n", "exit code: 7"] {
        assert!(log.contains(line), "{log}");
    }
    let list = template(&s, "GET", "?name=broken", &Value::Null, 200).await;
    assert!(list[0]["build_logs"].is_null(), "{list}");
    assert_no_builders();

    let stuck = start_build(&s, "stuck", "FROM alpine:3.22\nRUN sleep 500\n", 200).await;
    running_builder().await;
    drop(s);
    assert_ne!(builders(), "");
    let s = Server::start_with(&dir, backend, online).await;
    assert_no_builders();
    failed(&s, &stuck).await;
    assert_eq!(failed(&s, &broken).await, log);

    let mut s = s;
    let stopped = start_build(&s, "stopped", "FROM alpine:3.22\nRUN sleep 500\n", 200).await;
    running_builder().await;
    // Give BuildKit time to print its first steps.
    sleep(Duration::from_secs(15)).await;
    text(
        Command::new("kill")
            .arg(s.child.id().to_string())
            .output()
            .unwrap(),
    );
    assert!(s.child.wait().unwrap().success());
    assert_no_builders();
    drop(s);
    let s = Server::start_with(&dir, backend, online).await;
    let log = failed(&s, &stopped).await;
    assert!(log.contains("server stopped during build"), "{log}");
    assert!(log.contains("load build definition"), "{log}");
    for tpl in [&next, &base, &linked] {
        let path = format!("/{}", tpl["id"].as_str().unwrap());
        template(&s, "DELETE", &path, &Value::Null, 200).await;
    }
    drop(s);

    let offline = Server::start_with(&dir, backend, |c| {
        c.args(["--image", IMAGE, "--builds"]);
    })
    .await;
    let local = format!("FROM scratch\nCOPY {}/note /note\n", "d".repeat(120));
    let local = start_build(&offline, "local", &local, 200).await;
    ready(&offline, &local).await;
    let remote = start_build(&offline, "remote", "FROM alpine:3.22\n", 200).await;
    let log = failed(&offline, &remote).await;
    assert!(log.contains("docker.io/library/alpine:3.22"), "{log}");
    assert_no_builders();
    let path = format!("/{}", local["id"].as_str().unwrap());
    template(&offline, "DELETE", &path, &Value::Null, 200).await;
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
    let host = "example.com";
    let endpoint = (host, 443)
        .to_socket_addrs()
        .unwrap()
        .find(|addr| {
            // Some runners resolve names to a proxy on their own loopback, which guests cannot reach.
            addr.is_ipv4()
                && !addr.ip().is_loopback()
                && TcpStream::connect_timeout(addr, Duration::from_secs(3)).is_ok()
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
                json!("cat /workspace/marker; printf subfolder > /sub/marker; for d in /workspace /sub; do mkdir -p $d/own/deep; echo x > $d/own/deep/file; chmod 700 $d/own/deep $d/own; done")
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
    // Root owns some of the folders. An ordinary user cannot delete those alone.
    wait_empty(&dir.path().join("data/volumes"), "").await;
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
            let result = exec(&online, &path, network_probe(script)).await;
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
