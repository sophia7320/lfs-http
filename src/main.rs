use serde_json::{json, Value};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const REPO_ROOT: &str = "/srv/git/repositories";
const EXPORT_MARKER: &str = "git-daemon-export-ok";
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug)]
struct HttpError {
    status: u16,
    message: String,
}

impl HttpError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: &str) -> Self {
        Self::new(400, message)
    }

    fn not_found() -> Self {
        Self::new(404, "repository or object not found")
    }

    fn internal(message: &str) -> Self {
        Self::new(500, message)
    }
}

struct Route {
    repo: String,
    info_lfs: bool,
    kind: RouteKind,
}

enum RouteKind {
    Batch,
    Object(String),
}

fn main() {
    if let Err(err) = handle_request() {
        let body = json!({ "message": err.message }).to_string();
        let _ = write_response(err.status, "application/vnd.git-lfs+json", body.as_bytes());
    }
}

fn handle_request() -> Result<(), HttpError> {
    let method = env::var("REQUEST_METHOD")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let path_info = env::var("PATH_INFO").unwrap_or_default();
    let route = parse_route(&path_info)?;
    let repo_dir = resolve_public_repo(&route.repo)?;

    match route.kind {
        RouteKind::Batch => {
            if method != "POST" {
                return Err(HttpError::new(405, "POST required for batch endpoint"));
            }
            let body = read_body()?;
            let request: Value = serde_json::from_slice(&body)
                .map_err(|_| HttpError::bad_request("invalid JSON body"))?;
            let operation = request
                .get("operation")
                .and_then(Value::as_str)
                .ok_or_else(|| HttpError::bad_request("operation is required"))?;
            if operation != "download" {
                return Err(HttpError::new(403, "read-only endpoint"));
            }
            let objects = request
                .get("objects")
                .and_then(Value::as_array)
                .ok_or_else(|| HttpError::bad_request("objects array is required"))?;
            let base = base_url(&route.repo, route.info_lfs)?;
            let mut response_objects = Vec::with_capacity(objects.len());

            for item in objects {
                let oid_value = item
                    .get("oid")
                    .and_then(Value::as_str)
                    .ok_or_else(|| HttpError::bad_request("object oid is required"))?;
                let oid = validate_oid(oid_value)?;
                let requested_size = match item.get("size") {
                    None => 0,
                    Some(Value::Number(n)) => n
                        .as_u64()
                        .ok_or_else(|| HttpError::bad_request("invalid object size"))?,
                    Some(_) => return Err(HttpError::bad_request("invalid object size")),
                };

                match object_path(&repo_dir, &oid) {
                    Ok(path) => {
                        let size = fs::metadata(&path)
                            .map(|m| m.len())
                            .unwrap_or(requested_size);
                        let href = format!("{base}/objects/{oid}");
                        response_objects.push(json!({
                            "oid": oid,
                            "size": size,
                            "authenticated": false,
                            "actions": {
                                "download": {
                                    "href": href
                                }
                            }
                        }));
                    }
                    Err(err) if err.status == 404 => {
                        response_objects.push(json!({
                            "oid": oid,
                            "size": requested_size,
                            "error": {
                                "code": 404,
                                "message": "Object does not exist"
                            }
                        }));
                    }
                    Err(err) => return Err(err),
                }
            }

            let payload = json!({
                "transfer": "basic",
                "hash_algo": "sha256",
                "objects": response_objects
            });
            let bytes = serde_json::to_vec(&payload)
                .map_err(|_| HttpError::internal("response serialization failed"))?;
            write_response(200, "application/vnd.git-lfs+json", &bytes)
                .map_err(|_| HttpError::internal("response write failed"))?;
        }
        RouteKind::Object(oid) => {
            if method != "GET" && method != "HEAD" {
                return Err(HttpError::new(405, "GET or HEAD required"));
            }
            let path = object_path(&repo_dir, &oid)?;
            stream_file(&path, &method).map_err(|_| HttpError::internal("object stream failed"))?;
        }
    }

    Ok(())
}

fn parse_route(raw: &str) -> Result<Route, HttpError> {
    let trimmed = raw.strip_prefix('/').ok_or_else(HttpError::not_found)?;
    if trimmed.is_empty() {
        return Err(HttpError::not_found());
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(HttpError::not_found());
    }

    let last = parts[parts.len() - 1];
    let (kind, objects_idx) = if last == "batch" {
        (RouteKind::Batch, parts.len() - 2)
    } else {
        (RouteKind::Object(validate_oid(last)?), parts.len() - 2)
    };
    if parts[objects_idx] != "objects" {
        return Err(HttpError::not_found());
    }

    let mut repo_end = objects_idx;
    let mut info_lfs = false;
    if repo_end >= 2 && parts[repo_end - 2] == "info" && parts[repo_end - 1] == "lfs" {
        info_lfs = true;
        repo_end -= 2;
    }
    if repo_end == 0 {
        return Err(HttpError::not_found());
    }
    let repo = validate_repo(&parts[..repo_end])?;
    Ok(Route {
        repo,
        info_lfs,
        kind,
    })
}

fn validate_repo(parts: &[&str]) -> Result<String, HttpError> {
    if parts.is_empty() || parts.len() > 16 {
        return Err(HttpError::not_found());
    }
    let mut repo = String::new();
    for part in parts {
        if !valid_component(part) {
            return Err(HttpError::not_found());
        }
        if !repo.is_empty() {
            repo.push('/');
        }
        repo.push_str(part);
    }
    if !repo.ends_with(".git") {
        repo.push_str(".git");
    }
    if repo.len() > 200 {
        return Err(HttpError::not_found());
    }
    Ok(repo)
}

fn valid_component(part: &str) -> bool {
    let bytes = part.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

fn validate_oid(value: &str) -> Result<String, HttpError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HttpError::bad_request("invalid LFS object id"));
    }
    Ok(value.to_ascii_lowercase())
}

fn resolve_public_repo(repo: &str) -> Result<PathBuf, HttpError> {
    let root = fs::canonicalize(REPO_ROOT)
        .map_err(|_| HttpError::internal("repository root unavailable"))?;
    let candidate = root.join(repo);
    let path = fs::canonicalize(&candidate).map_err(|_| HttpError::not_found())?;
    if !path.starts_with(&root) || !path.is_dir() {
        return Err(HttpError::not_found());
    }
    if !path.join(EXPORT_MARKER).is_file() {
        return Err(HttpError::not_found());
    }
    Ok(path)
}

fn object_path(repo_dir: &Path, oid: &str) -> Result<PathBuf, HttpError> {
    let objects = repo_dir.join("lfs").join("objects");
    let objects_canon = fs::canonicalize(&objects).map_err(|_| HttpError::not_found())?;
    let candidate = objects_canon.join(&oid[0..2]).join(&oid[2..4]).join(oid);
    let path = fs::canonicalize(&candidate).map_err(|_| HttpError::not_found())?;
    if !path.starts_with(&objects_canon) || !path.is_file() {
        return Err(HttpError::not_found());
    }
    Ok(path)
}

fn base_url(repo: &str, info_lfs: bool) -> Result<String, HttpError> {
    let scheme = match env::var("HTTPS") {
        Ok(v) if !v.is_empty() && v != "off" && v != "0" => "https",
        _ => "http",
    };
    let host = env::var("HTTP_HOST")
        .ok()
        .filter(|h| valid_host(h))
        .or_else(default_host)
        .ok_or_else(|| HttpError::internal("request host unavailable"))?;
    let script = env::var("SCRIPT_NAME").unwrap_or_else(|_| "/cgi-bin/lfs".to_string());
    let script = script.trim_end_matches('/');
    let mut base = format!("{scheme}://{host}{script}/{repo}");
    if info_lfs {
        base.push_str("/info/lfs");
    }
    Ok(base)
}

fn default_host() -> Option<String> {
    let name = env::var("SERVER_NAME").ok()?;
    let name = if name.contains(':') && !name.starts_with('[') {
        format!("[{name}]")
    } else {
        name
    };
    match env::var("SERVER_PORT").ok() {
        Some(port) if port != "80" && port != "443" => Some(format!("{name}:{port}")),
        _ => Some(name),
    }
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'[' | b']' | b'-'))
}

fn read_body() -> Result<Vec<u8>, HttpError> {
    let length = env::var("CONTENT_LENGTH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    match length {
        Some(n) if n > MAX_BODY => Err(HttpError::new(413, "request body too large")),
        Some(n) => {
            let mut body = vec![0; n];
            io::stdin()
                .read_exact(&mut body)
                .map_err(|_| HttpError::bad_request("incomplete request body"))?;
            Ok(body)
        }
        None => {
            let mut body = Vec::new();
            io::stdin()
                .take((MAX_BODY + 1) as u64)
                .read_to_end(&mut body)
                .map_err(|_| HttpError::bad_request("failed to read request body"))?;
            if body.len() > MAX_BODY {
                Err(HttpError::new(413, "request body too large"))
            } else {
                Ok(body)
            }
        }
    }
}

fn write_response(status: u16, content_type: &str, body: &[u8]) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    write!(
        out,
        "Status: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\r\n",
        status_reason(status),
        content_type,
        body.len()
    )?;
    out.write_all(body)?;
    out.flush()
}

fn stream_file(path: &Path, method: &str) -> io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut out = io::BufWriter::with_capacity(64 * 1024, io::stdout().lock());
    write!(
        out,
        "Status: 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nCache-Control: public, max-age=3600\r\n\r\n"
    )?;
    if method != "HEAD" {
        io::copy(&mut file, &mut out)?;
    }
    out.flush()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "200 OK",
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        413 => "413 Payload Too Large",
        500 => "500 Internal Server Error",
        _ => "500 Internal Server Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_batch_path() {
        let route = parse_route("/testing.git/objects/batch").unwrap();
        assert_eq!(route.repo, "testing.git");
        assert!(!route.info_lfs);
        assert!(matches!(route.kind, RouteKind::Batch));
    }

    #[test]
    fn parses_git_lfs_default_path() {
        let route = parse_route("/testing.git/info/lfs/objects/batch").unwrap();
        assert_eq!(route.repo, "testing.git");
        assert!(route.info_lfs);
        assert!(matches!(route.kind, RouteKind::Batch));
    }

    #[test]
    fn parses_object_path() {
        let oid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let route = parse_route(&format!("/team/project/objects/{oid}")).unwrap();
        assert_eq!(route.repo, "team/project.git");
        assert!(matches!(&route.kind, RouteKind::Object(v) if v == oid));
    }

    #[test]
    fn rejects_traversal_and_bad_oid() {
        assert!(parse_route("/../objects/batch").is_err());
        assert!(parse_route("/repo/objects/not-an-oid").is_err());
        assert!(parse_route("/repo/objects/../../x").is_err());
    }
}
