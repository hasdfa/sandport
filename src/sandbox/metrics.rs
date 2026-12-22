use super::{App, Sandbox, now};
use crate::{Result, backend::http};
use futures_util::{StreamExt, stream};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Metrics {
    requested: AtomicI64,
    updating: tokio::sync::Mutex<()>,
    current: Mutex<Option<Sample>>,
}

#[derive(Clone)]
pub(super) struct Sample {
    at: Instant,
    pub ts: i64,
    pub cpu: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub disk: Option<f64>,
    counters: Value,
}

fn mib(n: u64) -> f64 {
    n as f64 / 1048576.
}

fn working_set(stats: &Value) -> Option<f64> {
    let used = stats["usage"].as_u64()?;
    let cache = &stats["stats"];
    let inactive = cache["total_inactive_file"]
        .as_u64()
        .or_else(|| cache["inactive_file"].as_u64())
        .filter(|v| *v < used)
        .unwrap_or_default();
    Some(mib(used - inactive))
}

fn cpu_percent(old: &Value, new: &Value) -> Option<f64> {
    let delta = |key: &str| {
        new.pointer(key)?
            .as_u64()?
            .checked_sub(old.pointer(key)?.as_u64()?)
    };
    let elapsed = delta("/system_cpu_usage")?;
    let cpus = new["online_cpus"].as_u64().or_else(|| {
        new["cpu_usage"]["percpu_usage"]
            .as_array()
            .map(|a| a.len() as u64)
    })?;
    let used = delta("/cpu_usage/total_usage")?;
    (elapsed > 0 && cpus > 0).then(|| 100. * cpus as f64 * used as f64 / elapsed as f64)
}

impl Metrics {
    fn recent(&self, age: Duration) -> Option<Sample> {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .filter(|s| s.at.elapsed() < age)
            .cloned()
    }

    pub(super) async fn read(&self, id: &str, running: bool) -> Result<Sample> {
        if running {
            self.requested.store(now(), Ordering::Relaxed);
        }
        if let Some(sample) = self.recent(Duration::from_secs(10)) {
            return Ok(sample);
        }
        self.update(id, running).await
    }

    async fn update(&self, id: &str, running: bool) -> Result<Sample> {
        let _guard = self.updating.lock().await;
        if let Some(sample) = self.recent(Duration::from_secs(2)) {
            return Ok(sample);
        }
        let path = format!("/containers/{id}/stats?stream=false&one-shot=true");
        let counters = async {
            if !running {
                return Ok((Value::Null, Value::Null));
            }
            let previous = match self.recent(Duration::from_secs(15)) {
                Some(sample) => sample.counters,
                None => {
                    let mut first = http::get(&path).await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    first["cpu_stats"].take()
                }
            };
            Ok::<_, crate::ApiError>((previous, http::get(&path).await?))
        };
        let disk_path = format!("/containers/{id}/json?size=true");
        let (stats, disk) = tokio::join!(counters, http::get(&disk_path));
        let (previous, mut stats) = stats?;
        let memory = &stats["memory_stats"];
        let sample = Sample {
            at: Instant::now(),
            ts: now(),
            cpu: cpu_percent(&previous, &stats["cpu_stats"]),
            used: working_set(memory),
            limit: memory["limit"].as_u64().map(mib),
            disk: disk.ok().and_then(|v| v["SizeRw"].as_u64()).map(mib),
            counters: stats
                .get_mut("cpu_stats")
                .map(Value::take)
                .unwrap_or_default(),
        };
        *self.current.lock().unwrap() = Some(sample.clone());
        Ok(sample)
    }
}

impl App {
    pub(crate) async fn collect_metrics(self: Arc<Self>) {
        if !http::enabled() {
            return;
        }
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let cutoff = now() - 15_000;
            let targets = self
                .boxes
                .lock()
                .await
                .values()
                .filter(|b| {
                    b.state == "running" && b.metrics.requested.load(Ordering::Relaxed) >= cutoff
                })
                .filter_map(|b: &Sandbox| {
                    Some((
                        b.container_target().ok()?,
                        b.metrics.clone(),
                        b.token.clone(),
                    ))
                })
                .collect::<Vec<_>>();
            stream::iter(targets)
                .for_each_concurrent(4, |(id, metrics, token)| async move {
                    tokio::select! {
                        _ = token.cancelled() => (),
                        _ = metrics.update(&id, true) => (),
                    }
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn cpu_and_memory_follow_docker_stats_semantics() {
        let old = json!({"cpu_usage":{"total_usage":10},"system_cpu_usage":20});
        let new = json!({"cpu_usage":{"total_usage":20},"system_cpu_usage":100,"online_cpus":4});
        assert_eq!(cpu_percent(&old, &new), Some(50.0));
        assert_eq!(cpu_percent(&new, &new), None);
        assert_eq!(cpu_percent(&new, &old), None);
        assert_eq!(
            working_set(&json!({"usage":2097152,"stats":{"inactive_file":1048576}})),
            Some(1.0)
        );
        assert_eq!(
            working_set(&json!({"usage":1048576,"stats":{"total_inactive_file":3145728}})),
            Some(1.0)
        );
        assert_eq!(working_set(&Value::Null), None);
    }
}
