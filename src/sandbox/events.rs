use super::{App, Sandbox};
use crate::{Result, backend::http};
use futures_util::StreamExt;
use serde_json::Value;
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

fn target(event: &Value) -> Option<&str> {
    let attributes = &event["Actor"]["Attributes"];
    match (event["Type"].as_str()?, event["Action"].as_str()?) {
        (
            "container",
            "start" | "kill" | "die" | "stop" | "destroy" | "pause" | "unpause" | "rename"
            | "restart" | "update",
        )
        | ("network", "connect" | "disconnect" | "destroy") => attributes["sandport.id"].as_str(),
        _ => None,
    }
}

impl App {
    pub(super) async fn refresh(&self, b: &mut Sandbox, cached: bool) -> Result<()> {
        let epoch = self.events.load(Ordering::Acquire);
        // Odd epochs have a live subscription. A reconnect invalidates every earlier snapshot.
        if cached
            && epoch % 2 == 1
            && b.inspected.is_some_and(|(at, version)| {
                version == epoch && at.elapsed() < Duration::from_secs(2)
            })
        {
            return Ok(());
        }
        let before = (
            b.state.clone(),
            b.ip.clone(),
            b.paused,
            b.generation.clone(),
        );
        b.inspect().await?;
        b.inspected = Some((Instant::now(), epoch));
        if before
            != (
                b.state.clone(),
                b.ip.clone(),
                b.paused,
                b.generation.clone(),
            )
        {
            self.publish(b).await?;
        } else if epoch % 2 == 1
            && let Some(row) = self.boxes.lock().await.get_mut(&b.id)
        {
            row.inspected = b.inspected;
        }
        Ok(())
    }

    async fn read_events(&self, body: axum::body::Body) {
        let mut frames = body.into_data_stream();
        let mut pending = Vec::new();
        while let Some(Ok(frame)) = frames.next().await {
            for part in frame.split_inclusive(|c| *c == b'\n') {
                if pending.len() + part.len() > 256 * 1024 {
                    return;
                }
                pending.extend_from_slice(part);
                if part.last() != Some(&b'\n') {
                    continue;
                }
                let Ok(event) = serde_json::from_slice::<Value>(&pending) else {
                    return;
                };
                pending.clear();
                let Some(id) = target(&event) else { continue };
                let Ok((_lease, mut b)) = self.checkout(id).await else {
                    continue;
                };
                if matches!(b.state.as_str(), "deleting" | "provisioning") {
                    continue;
                }
                if self.refresh(&mut b, false).await.is_err()
                    && let Some(row) = self.boxes.lock().await.get_mut(id)
                {
                    row.inspected = None;
                }
            }
        }
    }

    pub(crate) async fn watch_events(self: Arc<Self>) {
        if !http::enabled() {
            return;
        }
        let filter = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "filters",
                r#"{"type":["container","network"],"label":["sandport.id"]}"#,
            )
            .finish();
        loop {
            if let Ok(body) = http::stream(&format!("/events?{filter}")).await {
                self.events.fetch_add(1, Ordering::AcqRel);
                self.read_events(body).await;
                self.events.fetch_add(1, Ordering::AcqRel);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_lifecycle_events_invalidate_inspections() {
        let mut e = json!({"Type":"container","Action":"die","Actor":{"Attributes":{"sandport.id":"sbx_a"}}});
        assert_eq!(target(&e), Some("sbx_a"));
        e["Action"] = json!("exec_start: /.sandport --guest");
        assert_eq!(target(&e), None);
        e["Type"] = json!("network");
        e["Action"] = json!("disconnect");
        assert_eq!(target(&e), Some("sbx_a"));
        assert_eq!(target(&json!({"Type":"container","Action":"start"})), None);
    }
    #[test]
    fn replacing_a_running_container_cancels_the_old_session() {
        let mut b = Sandbox::default();
        b.running();
        let first = b.token.clone();
        b.set_generation("a@first".into());
        b.set_generation("a@first".into());
        assert!(!first.is_cancelled());
        b.set_generation("a@second".into());
        b.observed(true);
        assert!(first.is_cancelled());
        assert!(!b.token.is_cancelled());
    }
}
