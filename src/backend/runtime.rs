use super::{create_failed, http, network, unavailable};
use crate::{Config, Result, Sandbox, err};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

pub(super) fn object_id(data: &Value) -> Result<&str> {
    data["Id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(unavailable)
}

fn owned<'a>(data: &'a Value, sandbox: &str, kind: &str) -> Result<&'a str> {
    let labels = if kind == "containers" {
        &data["Config"]["Labels"]
    } else {
        &data["Labels"]
    };
    if labels["sandport.id"] != sandbox {
        return Err(unavailable());
    }
    object_id(data)
}

pub(super) async fn lookup(b: &Sandbox, kind: &str) -> Result<Option<Value>> {
    let suffix = if kind == "containers" { "/json" } else { "" };
    let path = format!("/{kind}/{}{suffix}", b.container());
    let (status, data) = http::request("GET", &path, None).await?;
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(unavailable());
    }
    owned(&data, &b.id, kind)?;
    Ok(Some(data))
}

pub(super) async fn env_keys(b: &Sandbox) -> Result<BTreeSet<String>> {
    let data = lookup(b, "containers").await?.ok_or_else(unavailable)?;
    Ok(data["Config"]["Env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str()?.split_once('=').map(|(key, _)| key.to_owned()))
        .collect())
}

pub(super) async fn inspect(b: &mut Sandbox) -> Result<()> {
    let Some(data) = lookup(b, "containers").await? else {
        b.set_generation(String::new());
        b.observed(false);
        b.state = "lost".into();
        b.ip.clear();
        b.paused = false;
        return Ok(());
    };
    let state = data["State"]["Status"].as_str().ok_or_else(unavailable)?;
    let started_at = data["State"]["StartedAt"]
        .as_str()
        .ok_or_else(unavailable)?;
    b.set_generation(format!("{}@{started_at}", object_id(&data)?));
    b.paused = state == "paused";
    if state == "running" {
        b.ip = data["NetworkSettings"]["Networks"][b.container()]["IPAddress"]
            .as_str()
            .and_then(|s| s.parse::<IpAddr>().ok())
            .ok_or_else(unavailable)?
            .to_string();
        b.observed(true);
    } else {
        b.observed(false);
        b.ip.clear();
        if b.state != "archived" {
            b.state = "stopped".into();
        }
    }
    Ok(())
}

pub(super) async fn transition(b: &Sandbox, action: &str) -> Result<()> {
    let suffix = if action == "stop" { "?t=5" } else { "" };
    let path = format!("/containers/{}/{action}{suffix}", b.container_target()?);
    let (status, _) = http::request("POST", &path, None).await?;
    if status.is_success() {
        Ok(())
    } else {
        Err(err(
            503,
            "container_transition_failed",
            "Docker could not change sandbox state",
        ))
    }
}

pub(super) async fn cleanup(b: &Sandbox) -> Result<bool> {
    let mut found = false;
    for kind in ["containers", "networks"] {
        let Some(data) = lookup(b, kind).await? else {
            continue;
        };
        found |= kind == "containers";
        let id = object_id(&data)?;
        let suffix = if kind == "containers" {
            "?force=true&v=true"
        } else {
            ""
        };
        let (status, _) = http::request("DELETE", &format!("/{kind}/{id}{suffix}"), None).await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(unavailable());
        }
    }
    Ok(found)
}

// The existing volume planner emits the same --mount pairs for every container backend.
fn mount(spec: &str) -> Result<Value> {
    let mut m = json!({});
    for part in spec.split(',') {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match key {
            "type" => m["Type"] = value.into(),
            "src" | "source" => m["Source"] = value.into(),
            "target" => m["Target"] = value.into(),
            "readonly" => m["ReadOnly"] = true.into(),
            "bind-recursive" if value == "writable" => {
                m["BindOptions"]["ReadOnlyNonRecursive"] = true.into()
            }
            "bind-propagation" => m["BindOptions"]["Propagation"] = value.into(),
            "volume-nocopy" => m["VolumeOptions"]["NoCopy"] = true.into(),
            "volume-driver" => m["VolumeOptions"]["DriverConfig"]["Name"] = value.into(),
            "volume-subpath" => m["VolumeOptions"]["Subpath"] = value.into(),
            "volume-opt" => {
                let (k, v) = value.split_once('=').ok_or_else(unavailable)?;
                m["VolumeOptions"]["DriverConfig"]["Options"][k] = v.into();
            }
            _ => return Err(unavailable()),
        }
    }
    Ok(m)
}

pub(super) async fn create(
    b: &mut Sandbox,
    c: &Config,
    image: &str,
    entry: &str,
    env: &BTreeMap<String, String>,
    mounts: &[String],
    internet: bool,
) -> Result<()> {
    let mut binds =
        vec![json!({"Type":"bind","Source":c.executable,"Target":"/.sandport","ReadOnly":true})];
    for pair in mounts.chunks(2) {
        if pair.len() != 2 || pair[0] != "--mount" {
            return Err(unavailable());
        }
        binds.push(mount(&pair[1])?);
    }
    // Older daemons silently ignore unsupported subpath and recursive bind options.
    let version = if binds.iter().any(|m| {
        m["VolumeOptions"]["Subpath"].is_string()
            || m["BindOptions"]["ReadOnlyNonRecursive"] == true
    }) {
        "/v1.45"
    } else {
        ""
    };
    // Inspecting a container repeats its image's config. Past the reply limit it could never be removed.
    if image != c.image {
        let name = percent_encoding::utf8_percent_encode(image, percent_encoding::NON_ALPHANUMERIC);
        http::request_limited("GET", &format!("/images/{name}/json"), None, 256 << 10)
            .await
            .map_err(|_| {
                err(
                    503,
                    "image_unavailable",
                    "Cannot inspect the template image, or its configuration exceeds 256 KiB",
                )
            })?;
    }
    let network = network::create(b, internet, None).await?;
    let vars: Vec<_> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let profile = b.container_profile(c, entry);
    let mut payload = json!({
        "Image":image, "Labels":{"sandport.id":b.id}, "Env":vars,
        // The engine starts each health check from the host, outside the sandbox's CPU limit.
        "Healthcheck":{"Test":["NONE"]},
        "HostConfig":{
            "Init":true, "NetworkMode":network, "CapDrop":["ALL"], "CapAdd":profile.capabilities,
            "NanoCpus":u64::from(b.cpu)*1_000_000_000,"Memory":u64::from(b.ram)<<20,
            "PidsLimit":512,"LogConfig":{"Config":{"max-size":"10m","max-file":"2"}},
            "Mounts":binds
        }
    });
    if let Some(opt) = profile.security_opt {
        payload["HostConfig"]["SecurityOpt"] = json!([opt]);
    }
    if internet && !c.sandbox_dns.is_empty() {
        payload["HostConfig"]["Dns"] = json!(c.sandbox_dns);
    }
    if c.limits.disk_quota_gb != 0 {
        payload["HostConfig"]["StorageOpt"] = json!({"size":format!("{}G",b.disk)});
    }
    if !entry.is_empty() {
        let mut words = entry.split_whitespace();
        payload["Entrypoint"] = json!([words.next().ok_or_else(unavailable)?]);
        payload["Cmd"] = json!(words.collect::<Vec<_>>());
    } else if profile.idle {
        payload["Entrypoint"] = json!(["/.sandport"]);
        payload["Cmd"] = json!(["--idle"]);
        payload["WorkingDir"] = "/workspace".into();
    }
    let path = format!("{version}/containers/create?name={}", b.container());
    let (status, data) = http::request("POST", &path, Some(&payload)).await?;
    if !status.is_success() {
        return Err(if c.limits.disk_quota_gb != 0 {
            err(
                503,
                "quota_unavailable",
                "Docker storage driver rejected the disk quota",
            )
        } else if status == StatusCode::NOT_FOUND {
            err(
                503,
                "image_unavailable",
                "Docker requires a preloaded sandbox image",
            )
        } else {
            create_failed()
        });
    }
    b.set_generation(format!("{}@", object_id(&data)?));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deletes_require_a_matching_label_and_full_object_id() {
        let id = "a".repeat(64);
        let mut c = json!({"Id":id, "Config":{"Labels":{"sandport.id":"sandbox"}}});
        assert_eq!(owned(&c, "sandbox", "containers").unwrap(), id);
        assert!(owned(&c, "other", "containers").is_err());
        assert!(owned(&c, "sandbox", "networks").is_err());
        c["Id"] = "short".into();
        assert!(owned(&c, "sandbox", "containers").is_err());
        let n = json!({"Id":id,"Labels":{"sandport.id":"sandbox"}});
        assert_eq!(owned(&n, "sandbox", "networks").unwrap(), id);
        assert!(owned(&n, "other", "networks").is_err());
    }
    #[test]
    fn mounts_preserve_subpath_and_live_propagation() {
        let v = mount("type=volume,source=sandport-v,volume-driver=local,volume-nocopy,volume-opt=type=none,volume-opt=o=bind,volume-opt=device=/my=root,target=/data,volume-subpath=foo,readonly").unwrap();
        assert_eq!(
            v,
            json!({"Type":"volume","Source":"sandport-v","Target":"/data","ReadOnly":true,
            "VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"type":"none","o":"bind","device":"/my=root"}},"NoCopy":true,"Subpath":"foo"}})
        );
        let m = mount("type=bind,src=/live,target=/drives,readonly,bind-recursive=writable,bind-propagation=rslave").unwrap();
        assert_eq!(
            m["BindOptions"],
            json!({"ReadOnlyNonRecursive":true,"Propagation":"rslave"})
        );
        assert!(mount("type=bind,src=/live,target=/data,unexpected=ignored").is_err());
    }
}
