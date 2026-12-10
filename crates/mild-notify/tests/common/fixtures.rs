//! Recorded provider responses (tests/fixtures/<provider>/*.json) as
//! wiremock responses.

use std::path::{Path, PathBuf};

use serde_json::Value;
use wiremock::ResponseTemplate;

pub fn path(provider: &str, file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(provider)
        .join(file)
}

/// The raw bytes of a fixture file.
pub fn bytes(provider: &str, file: &str) -> Vec<u8> {
    let p = path(provider, file);
    std::fs::read(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

pub fn json(provider: &str, file: &str) -> Value {
    serde_json::from_slice(&bytes(provider, file)).unwrap()
}

/// `{ "status", "headers", "body" }` as a wiremock response.
pub fn response(provider: &str, name: &str) -> ResponseTemplate {
    let f = json(provider, &format!("{name}.json"));
    let status = f["status"].as_u64().expect("status") as u16;
    let headers = f["headers"].as_object().cloned().unwrap_or_default();
    let content_type = headers
        .get("content-type")
        .and_then(Value::as_str)
        .unwrap_or("application/json")
        .to_owned();
    let mut template = ResponseTemplate::new(status);
    for (name, value) in &headers {
        if name != "content-type" {
            template = template.insert_header(name.as_str(), value.as_str().unwrap());
        }
    }
    let body = match &f["body"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    template.set_body_raw(body, &content_type)
}
