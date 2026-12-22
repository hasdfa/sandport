use super::{App, Boxes, Sandbox, err, id, now};
use crate::{Config, Result, backend, guest};
use std::{fs, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

fn fits(c: &Config, boxes: &Boxes, cpu: u32, ram: u32) -> bool {
    let l = &c.limits;
    boxes.len() < l.max_sandboxes as usize
        && (l.max_cpu == 0
            || boxes.values().map(|b| u64::from(b.cpu)).sum::<u64>() + u64::from(cpu)
                <= u64::from(l.max_cpu))
        && (l.max_memory_mb == 0
            || boxes.values().map(|b| u64::from(b.ram)).sum::<u64>() + u64::from(ram)
                <= u64::from(l.max_memory_mb))
}

impl App {
    // Admission serializes assignment. A used sandbox is never returned to the pool.
    pub(super) async fn admit(
        &self,
        b: &mut Sandbox,
        eligible: bool,
    ) -> Result<Option<guest::Sessions>> {
        let c = &self.config;
        loop {
            let boxes = self.boxes.lock().await;
            let spare = boxes.values().find(|r| r.standby && r.state == "running");
            let matches = eligible
                && b.template == "default"
                && b.cpu == 2
                && b.ram == 4096
                && b.disk == c.limits.disk_quota_gb;
            if matches && let Some(mut ready) = spare.cloned() {
                drop(boxes);
                let original = ready.generation.clone();
                ready.inspect().await?;
                if ready.state == "running" && ready.generation == original {
                    b.id = ready.id;
                    b.ip = ready.ip;
                    b.generation = original;
                    return Ok(Some(ready.guest));
                }
                self.remove(&mut ready).await?;
                continue;
            }
            if fits(c, &boxes, b.cpu, b.ram) {
                return Ok(None);
            }
            if spare.is_none()
                && let Some(pending) = boxes
                    .values()
                    .find(|r| r.standby && r.state == "provisioning")
            {
                // Provisioning releases admission before booting. Let it finish before evicting.
                let mut pending = pending.clone();
                drop(boxes);
                let _lease = pending.gate.clone().lock_owned().await;
                let unfinished = self
                    .boxes
                    .lock()
                    .await
                    .get(&pending.id)
                    .is_some_and(|r| r.standby && r.state == "provisioning");
                if unfinished {
                    self.remove(&mut pending).await?;
                }
                continue;
            }
            let mut spare = spare.cloned().ok_or_else(|| {
                err(
                    409,
                    "capacity",
                    "Sandbox, CPU or memory reservation limit reached",
                )
            })?;
            drop(boxes);
            self.remove(&mut spare).await?;
        }
    }

    pub(super) async fn maintain_spare(&self, sid: &str) -> Result<()> {
        let _admission = self.admission.lock().await;
        let Some(mut b) = self
            .boxes
            .lock()
            .await
            .get(sid)
            .filter(|b| b.standby)
            .cloned()
        else {
            return Ok(());
        };
        if b.gate.try_lock().is_err() {
            return Ok(());
        }
        if b.state == "running" {
            let original = b.generation.clone();
            b.inspect().await?;
            if b.state == "running" && b.generation == original {
                return Ok(());
            }
        }
        self.remove(&mut b).await
    }

    async fn replenish(&self) -> Result<bool> {
        let c = &self.config;
        let admission = self.admission.lock().await;
        {
            let boxes = self.boxes.lock().await;
            if boxes.values().filter(|b| b.standby).count() >= c.warm_pool as usize
                || !fits(c, &boxes, 2, 4096)
            {
                return Ok(false);
            }
        }
        let mut b = Sandbox {
            id: format!("sbx_{}", id()),
            backend: c.backend.clone(),
            template: c.template.clone(),
            state: "provisioning".into(),
            standby: true,
            created: now(),
            cpu: 2,
            ram: 4096,
            disk: c.limits.disk_quota_gb,
            ..Default::default()
        };
        if b.disk > 0 {
            backend::check_quota_driver().await?;
        }
        // The durable row remains provisioning until a claim, so startup discards any leftovers.
        let _lease = b.gate.clone().lock_owned().await;
        self.publish(&b).await?;
        drop(admission);
        let prepare = async {
            fs::create_dir_all(b.path(c).join("workspace"))?;
            b.boot(c, &c.image, "", &Default::default(), &[], c.internet)
                .await?;
            b.guest.prewarm(&b.container_target()?).await
        }
        .await;
        if let Err(e) = prepare {
            self.remove(&mut b).await?;
            return Err(e);
        }
        self.boxes.lock().await.insert(b.id.clone(), b);
        Ok(true)
    }

    pub(crate) async fn warm_pool(self: Arc<Self>, shutdown: CancellationToken) {
        if self.config.warm_pool == 0 {
            return;
        }
        while !shutdown.is_cancelled() {
            match self.replenish().await {
                Ok(true) => continue,
                Ok(false) => tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = self.pool_changed.notified() => {}
                },
                Err(e) => {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"prewarm_failed","code":e.code})
                    );
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                    }
                }
            }
        }
        let _admission = self.admission.lock().await;
        let spares = self
            .boxes
            .lock()
            .await
            .values()
            .filter(|b| b.standby)
            .cloned()
            .collect::<Vec<_>>();
        for mut b in spares {
            if let Err(e) = self.remove(&mut b).await {
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"pool_cleanup_failed","code":e.code})
                );
            }
        }
    }
}
