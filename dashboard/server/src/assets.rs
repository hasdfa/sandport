use crate::err;
use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::path::Path;

const ASSET_LIMIT: u64 = 16 << 20;

fn content_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

fn safe_name(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Serves `index.html`, top-level public files and `assets/<file>` only.
/// Extensionless paths are client-side routes and get the index.
pub async fn serve(dist: &Path, path: &str) -> Response {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (rel, immutable) = match parts.as_slice() {
        [""] | ["index.html"] => ("index.html".to_string(), false),
        ["assets", name] if safe_name(name) && content_type(name).is_some() => {
            (format!("assets/{name}"), true)
        }
        [name] if safe_name(name) && content_type(name).is_some() && !name.ends_with(".html") => {
            (name.to_string(), false)
        }
        [.., last] if !last.contains('.') && parts[0] != "assets" => {
            ("index.html".to_string(), false)
        }
        _ => return not_found(),
    };
    let file = dist.join(&rel);
    let bytes = match tokio::fs::symlink_metadata(&file).await {
        Ok(m) if m.is_file() && m.len() <= ASSET_LIMIT => tokio::fs::read(&file).await.ok(),
        _ => None,
    };
    let Some(bytes) = bytes else {
        return if rel == "index.html" {
            err(
                503,
                "dashboard_not_built",
                "Dashboard UI is not built. Set DASHBOARD_DIST to the Vite dist directory.",
            )
            .into_response()
        } else {
            not_found()
        };
    };
    let mut res = (StatusCode::OK, bytes).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&rel).unwrap_or("application/octet-stream")),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    res
}

fn not_found() -> Response {
    err(404, "not_found", "Not found").into_response()
}
