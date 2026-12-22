use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::{Compression, write::GzEncoder};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    env, fs,
    io::Write,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;

const HOST: &str = "sandport.test";
const DOCKERFILE: &str = r#"FROM redis:8
USER root
RUN groupadd -g 1000 kortix && useradd --create-home -u 1000 -g kortix kortix && mkdir -p /workspace /opt/kortix && chown kortix:kortix /workspace /opt/kortix
COPY --chmod=755 kortix-agent kortix-entrypoint bridge /usr/local/bin/
RUN printf '#!/bin/sh\n/usr/local/bin/bridge &\nexec /usr/local/bin/kortix-entrypoint\n' >/usr/local/bin/start && chmod 755 /usr/local/bin/start
WORKDIR /workspace
USER kortix
ENV HOME=/home/kortix
"#;

fn build_context(dir: &Path) {
    let input = |key| {
        let path = PathBuf::from(env::var_os(key).unwrap_or_else(|| panic!("set {key}")));
        assert!(path.is_file(), "{key} must name a regular file");
        path
    };
    let agent = input("KORTIX_AGENT_BIN");
    let entry = input("KORTIX_ENTRYPOINT");
    assert!(
        Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                "x86_64-unknown-linux-musl",
                "tests/kortix/bridge.rs",
                "-o"
            ])
            .arg(dir.join("bridge"))
            .status()
            .unwrap()
            .success()
    );
    fs::write(dir.join("Dockerfile"), DOCKERFILE).unwrap();
    let file = fs::File::create(dir.join("context.tar.gz")).unwrap();
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::fast()));
    for (name, path) in [
        ("Dockerfile", dir.join("Dockerfile")),
        ("bridge", dir.join("bridge")),
        ("kortix-agent", agent),
        ("kortix-entrypoint", entry),
    ] {
        tar.append_path_with_name(path, name).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap();
}

fn certificates(dir: &Path) {
    let openssl = |args: &str| {
        assert!(
            Command::new("openssl")
                .current_dir(dir)
                .args(args.split_whitespace())
                .output()
                .unwrap()
                .status
                .success(),
            "temporary certificate setup failed"
        );
    };
    openssl(
        "req -x509 -nodes -days 1 -newkey rsa:2048 -subj /CN=TestCA -keyout ca.key -out ca.pem -addext basicConstraints=critical,CA:TRUE",
    );
    openssl(
        "req -new -nodes -newkey rsa:2048 -subj /CN=sandport.test -keyout server.key -out server.csr",
    );
    fs::write(
        dir.join("server.ext"),
        "subjectAltName=DNS:sandport.test\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    openssl(
        "x509 -req -days 1 -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -extfile server.ext -out server.pem",
    );
}

pub struct Server {
    pub dir: TempDir,
    pub origin: String,
    pub agent_key: String,
    auth: String,
    resolve: String,
    child: Child,
    cleanup: Vec<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        while let Some(path) = self.cleanup.pop() {
            let output = self
                .curl("DELETE", &path, &self.auth, None)
                .wait_with_output();
            if !output.is_ok_and(|o| {
                o.status.success()
                    && [b"200", b"204", b"404"]
                        .iter()
                        .any(|s| o.stdout.ends_with(*s))
            }) {
                eprintln!("cleanup failed for {path}");
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    pub fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        assert!(
            Command::new("docker")
                .env_clear()
                .env("HOME", root)
                .env("PATH", "/usr/bin:/bin")
                .args(["image", "inspect", "redis:8"])
                .output()
                .unwrap()
                .status
                .success(),
            "cache redis:8 for the Debian userspace before running this test"
        );
        certificates(root);
        build_context(root);
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let origin = format!("https://{HOST}:{}", addr.port());
        let key = Uuid::new_v4().to_string();
        let binary =
            env::var_os("SANDPORT_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_sandport").into());
        let child = Command::new(fs::canonicalize(binary).unwrap())
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("SANDPORT_KEY", &key)
            .args([
                "--backend",
                "docker",
                "--builds",
                "--data",
                "data",
                "--listen",
                &addr.to_string(),
                "--origin",
                &origin,
                "--tls-cert",
                "server.pem",
                "--tls-key",
                "server.key",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self {
            dir,
            origin,
            agent_key: Uuid::new_v4().to_string(),
            auth: format!("Authorization: Bearer {key}"),
            resolve: format!("{HOST}:{}:127.0.0.1", addr.port()),
            child,
            cleanup: vec![],
        };
        for _ in 0..100 {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "Sandport startup failed"
            );
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            sleep(Duration::from_millis(50));
        }
        assert_eq!(
            server.request("GET", "/healthz", "", None, 200)["backend"],
            "docker"
        );
        server.request("GET", "/v1/sandboxes", "", None, 401);
        server
    }

    // Keep service credentials and the signed upload URL out of argv.
    fn curl(&self, method: &str, path: &str, headers: &str, data: Option<&str>) -> Child {
        assert!(path.starts_with('/') && !path.contains(['\n', '\r', '"', '\\']));
        let mut cmd = Command::new("curl");
        cmd.current_dir(&self.dir).env_clear().args([
            "-q",
            "--silent",
            "--no-buffer",
            "--max-time",
            "120",
            "--http1.1",
            "--resolve",
            &self.resolve,
            "--cacert",
            "ca.pem",
            "--request",
            method,
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
        ]);
        if let Some(data) = data {
            cmd.args(["--data-binary", data]);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "url = \"{}{path}\"", self.origin).unwrap();
        for header in headers.lines() {
            assert!(!header.contains(['"', '\\']));
            writeln!(input, "header = \"{header}\"").unwrap();
        }
        child
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        headers: &str,
        body: Option<&Value>,
        expected: u16,
    ) -> Value {
        let headers = format!("{headers}\nContent-Type: application/json");
        let data = body.map(|v| {
            fs::write(self.dir.path().join("input.json"), v.to_string()).unwrap();
            "@input.json"
        });
        let out = self
            .curl(method, path, &headers, data)
            .wait_with_output()
            .unwrap();
        assert!(out.status.success(), "curl failed with {}", out.status);
        let raw = String::from_utf8(out.stdout).unwrap();
        let (payload, code) = raw.rsplit_once('\n').unwrap();
        let value = if payload.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(payload).expect("expected JSON response")
        };
        if expected != 0 {
            assert_eq!(
                code,
                expected.to_string(),
                "{method} {path}, error code {}",
                value["code"]
            );
        }
        value
    }

    pub fn api(&self, method: &str, path: &str, body: Option<&Value>, expected: u16) -> Value {
        self.request(method, path, &self.auth, body, expected)
    }

    pub fn build(&mut self) -> String {
        let grant = self.api(
            "POST",
            "/v1/templates/from-build/presign",
            Some(&json!({})),
            200,
        );
        let path = grant["upload_url"]
            .as_str()
            .unwrap()
            .strip_prefix(&self.origin)
            .unwrap();
        assert!(path.starts_with("/upload/"));
        let out = self
            .curl("PUT", path, "", Some("@context.tar.gz"))
            .wait_with_output()
            .unwrap();
        assert!(
            out.status.success() && out.stdout.ends_with(b"200"),
            "signed upload failed"
        );
        let name = format!("kortix-{}", Uuid::new_v4());
        let tpl = self.api(
            "POST",
            "/v1/templates/from-build",
            Some(&json!({
                "name":name,"context_s3_key":grant["context_s3_key"],"dockerfile":"Dockerfile",
                "entrypoint":"/usr/local/bin/start","default_cpu":2,"default_ram_mb":4096,
                "default_disk_gb":20,"size_mb":20480
            })),
            200,
        );
        let id = tpl["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/templates/{id}");
        self.cleanup.push(path.clone());
        for _ in 0..620 {
            let status = self.api("GET", &path, None, 200);
            assert_eq!(status["name"], name);
            if status["state"] == "ready" {
                return id;
            }
            assert_eq!(status["state"], "building", "{}", status["build_logs"]);
            sleep(Duration::from_secs(1));
        }
        panic!("template build timed out")
    }

    pub fn volume(&mut self, name: &str) -> PathBuf {
        let path = format!("/v1/volumes/{name}");
        let row = self.api("PUT", &path, Some(&json!({"sync_mode":"git"})), 201);
        self.cleanup.push(path);
        self.dir
            .path()
            .join("data/volumes")
            .join(name)
            .join(row["id"].as_str().unwrap())
    }

    pub fn create(&mut self, body: &Value) -> Value {
        let path = "/v1/sandboxes?wait_for_state=running&wait_timeout_ms=60000";
        let headers = format!("{}\nIdempotency-Key: {}", self.auth, Uuid::new_v4());
        let row = self.request("POST", path, &headers, Some(body), 201);
        self.cleanup
            .push(format!("/v1/sandboxes/{}", row["id"].as_str().unwrap()));
        assert_eq!(row["state"], "running");
        let replay = self.request("POST", path, &headers, Some(body), 200);
        assert_eq!(row["id"], replay["id"]);
        assert_eq!(replay["replayed"], true);
        row
    }

    pub fn remove(&mut self, path: &str, status: u16) {
        self.api("DELETE", path, None, status);
        self.cleanup.retain(|p| p != path);
    }

    pub fn headers(&self, id: &str, link: &Value) -> String {
        let now = chrono::Utc::now().timestamp();
        let payload = URL_SAFE_NO_PAD.encode(
            json!({"userId":"test","sandboxId":id,
            "sandboxRole":"owner","scopes":[],"iat":now,"exp":now+300})
            .to_string(),
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(self.agent_key.as_bytes()).unwrap();
        mac.update(payload.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!(
            "x-pt-preview-token: {}\nAuthorization: Bearer {}\nX-Kortix-User-Context: {payload}.{sig}",
            link["token"].as_str().unwrap(),
            self.agent_key
        )
    }

    pub fn events(&self, path: &str, headers: &str) -> Child {
        self.curl("GET", path, headers, None)
    }
}
