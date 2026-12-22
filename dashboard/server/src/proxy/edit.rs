use super::{
    App, Bytes, Error, HeaderMap, HeaderValue, Kind, Request, Response, StatusCode, err, exchange,
    header, reply,
};
use axum::body::to_bytes;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const GUEST_LIMIT: usize = 256 << 10;
const VOLUME_LIMIT: usize = 64 << 10;

fn text(data: &[u8]) -> bool {
    !data.contains(&0) && std::str::from_utf8(data).is_ok()
}

fn tag(version: &str) -> Result<HeaderValue, Error> {
    if version.len() != 64 || !version.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(err(
            502,
            "invalid_version",
            "Invalid file version from Sandport",
        ));
    }
    Ok(format!("\"{version}\"").parse().unwrap())
}

fn digest(data: &[u8]) -> HeaderValue {
    tag(&hex::encode(Sha256::digest(data))).unwrap()
}

pub(super) fn tag_guest(headers: &mut HeaderMap, data: &[u8]) {
    if data.len() <= GUEST_LIMIT
        && headers.get("x-pt-eof").is_some_and(|v| v == "true")
        && headers.get("x-total-bytes") == Some(&HeaderValue::from(data.len()))
        && text(data)
    {
        headers.insert(header::ETAG, digest(data));
    }
}

fn changed() -> Error {
    err(
        412,
        "file_changed",
        "The file has changed or was removed. Reload it before saving.",
    )
}

#[derive(Deserialize)]
struct Version {
    version: String,
    mode: Option<u32>,
    size: u64,
}

fn version(data: &[u8]) -> Result<Version, Error> {
    serde_json::from_slice(data)
        .map_err(|_| err(502, "invalid_version", "Missing file details from Sandport"))
}

pub(super) async fn save(app: &App, path: &str, req: Request) -> Result<Response, Error> {
    let query = req.uri().query().unwrap_or_default();
    if !query.starts_with("path=") || query.len() == 5 || query.contains('&') {
        return Err(err(
            400,
            "invalid_query",
            "A save requires only the file path",
        ));
    }
    let expected = req
        .headers()
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|s| tag(s).ok())
        .ok_or_else(|| {
            err(
                428,
                "version_required",
                "Open the current file before saving",
            )
        })?;
    let plain = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("text/plain")
        });
    if !plain {
        return Err(err(415, "unsupported_media_type", "Send UTF-8 text/plain"));
    }
    let guest = path.ends_with("/atomic");
    let limit = if guest { GUEST_LIMIT } else { VOLUME_LIMIT };
    let mut target = format!("{}{path}?{query}", app.config.upstream);
    let base = path.rsplit_once('/').unwrap().0;
    let check = if guest {
        format!("{}{base}?{query}&limit={}", app.config.upstream, limit + 1)
    } else {
        format!("{}{base}/stat?{query}", app.config.upstream)
    };
    let body = to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| err(413, "edit_too_large", "Text exceeds the editor size limit"))?;
    if !text(&body) {
        return Err(err(
            415,
            "invalid_text",
            "Only UTF-8 text without NUL bytes can be saved",
        ));
    }

    // Sandport v1.0 guest files lack If-Match. Serialize dashboard saves and
    // compare the full current content immediately before atomic replacement.
    let _guard = if guest {
        Some(
            app.upstream
                .guest_write
                .try_lock()
                .map_err(|_| err(409, "save_busy", "Another save is in progress. Try again."))?,
        )
    } else {
        None
    };
    let kind = if guest { Kind::File } else { Kind::Json };
    let (status, mut headers, current) =
        exchange(app, hyper::Request::get(check), Bytes::new(), kind).await?;
    if status == StatusCode::NOT_FOUND {
        return Err(changed());
    }
    if !status.is_success() {
        return reply(kind, status, &headers, current);
    }
    let mut put = hyper::Request::builder()
        .method("PUT")
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if guest {
        headers.remove(header::ETAG);
        tag_guest(&mut headers, &current);
        if headers.get(header::ETAG) != Some(&expected) {
            return Err(changed());
        }
    } else {
        let meta = version(&current)?;
        if tag(&meta.version)? != expected || meta.size > limit as u64 {
            return Err(changed());
        }
        // The volume API defaults to 0666 on replacement, even for private files.
        let mode = meta
            .mode
            .filter(|m| (1..=0o777).contains(m))
            .ok_or_else(|| {
                err(
                    409,
                    "invalid_mode",
                    "Cannot preserve these file permissions",
                )
            })?;
        target.push_str(&format!("&mode={mode:o}"));
        put = put.header(header::IF_MATCH, expected);
    }
    let (status, headers, result) =
        exchange(app, put.uri(target), body.clone(), Kind::Json).await?;
    let mut res = reply(Kind::Json, status, &headers, result.clone())?;
    if status.is_success() {
        let next = if guest {
            digest(&body)
        } else {
            tag(&version(&result)?.version)?
        };
        res.headers_mut().insert(header::ETAG, next);
    }
    Ok(res)
}
