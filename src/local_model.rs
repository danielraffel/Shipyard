//! Optional advisory provider for OpenAI-compatible local models.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A provider that can offer advice without owning a Shipyard decision.
pub trait ConsultProvider {
    /// Return a structured answer or a deterministic abstention.
    fn consult(&self, prompt: &str, schema: Option<&str>) -> ConsultAnswer;
}

/// Structured provider result. `abstain` is true for every fallback.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsultAnswer {
    /// Parsed JSON answer, or an abstention object.
    pub answer: Value,
    /// Why the provider abstained, when it did.
    pub reason: Option<String>,
    /// Request latency in milliseconds.
    pub latency_ms: u128,
}

/// Configuration and HTTP implementation for an OpenAI-compatible endpoint.
pub struct OpenAiProvider {
    endpoint: String,
    model: String,
    timeout: Duration,
}

impl OpenAiProvider {
    /// Build a provider from `[local_model]`, with safe defaults.
    #[must_use]
    pub fn from_config(config: &toml::Table) -> Self {
        let section = config.get("local_model").and_then(toml::Value::as_table);
        let string = |key, default: &str| {
            section
                .and_then(|s| s.get(key))
                .and_then(toml::Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let timeout_ms = u64::try_from(
            section
                .and_then(|s| s.get("timeout_ms"))
                .and_then(toml::Value::as_integer)
                .unwrap_or(5_000)
                .clamp(1, 120_000),
        )
        .expect("timeout is clamped positive");
        Self {
            endpoint: string("endpoint", "http://127.0.0.1:11234/v1"),
            model: string("model", "Qwen4-35B-A3B"),
            timeout: Duration::from_millis(timeout_ms),
        }
    }
}

impl ConsultProvider for OpenAiProvider {
    fn consult(&self, prompt: &str, schema: Option<&str>) -> ConsultAnswer {
        let started = Instant::now();
        let abstain = |reason: String| ConsultAnswer {
            answer: json!({"abstain": true, "reason": reason}),
            reason: Some(reason),
            latency_ms: started.elapsed().as_millis(),
        };
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(self.timeout))
            .build()
            .new_agent();
        if !is_loopback(&self.endpoint) {
            return abstain("endpoint is not a loopback address".to_owned());
        }
        match agent
            .get(format!("{}/models", self.endpoint.trim_end_matches('/')))
            .call()
        {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                return abstain(format!("health check returned HTTP {}", response.status()));
            }
            Err(error) => return abstain(format!("health check failed: {error}")),
        }
        let mut body = json!({"model": self.model, "messages": [{"role": "user", "content": prompt}], "temperature": 0});
        body["response_format"] = match schema {
            Some(schema) => {
                let schema: Value = match serde_json::from_str(schema) {
                    Ok(schema) => schema,
                    Err(error) => return abstain(format!("schema is not valid JSON: {error}")),
                };
                json!({"type": "json_schema", "json_schema": {"name": "shipyard_consult", "strict": true, "schema": schema}})
            }
            None => json!({"type": "json_object"}),
        };
        let response = match agent
            .post(format!(
                "{}/chat/completions",
                self.endpoint.trim_end_matches('/')
            ))
            .header("content-type", "application/json")
            .send(body.to_string())
        {
            Ok(response) => response,
            Err(error) => return abstain(format!("request failed: {error}")),
        };
        if response.status().as_u16() / 100 != 2 {
            return abstain(format!("endpoint returned HTTP {}", response.status()));
        }
        let value: Value = match response
            .into_body()
            .read_to_string()
            .ok()
            .and_then(|body| serde_json::from_str(&body).ok())
        {
            Some(value) => value,
            None => return abstain("invalid JSON response".to_owned()),
        };
        let content = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str(text).ok());
        match content {
            Some(answer) => ConsultAnswer {
                answer,
                reason: None,
                latency_ms: started.elapsed().as_millis(),
            },
            None => abstain("response did not contain schema-constrained JSON".to_owned()),
        }
    }
}

/// The endpoint is local-only: a repository-controlled config must not send
/// prompts, which may carry diffs and logs, to a remote host.
fn is_loopback(endpoint: &str) -> bool {
    let rest = endpoint.strip_prefix("http://").unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Userinfo (`localhost:1@evil.example`) makes the real host differ from
    // the text before the first ':'.
    if authority.contains('@') || authority.contains('\\') {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Resolve whether a named use is enabled. Missing policy is always off.
#[must_use]
pub fn use_mode<'a>(config: &'a toml::Table, use_name: &str) -> &'a str {
    config
        .get("local_model")
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get("uses"))
        .and_then(toml::Value::as_table)
        .and_then(|uses| uses.get(use_name))
        .and_then(toml::Value::as_str)
        .filter(|mode| *mode == "shadow")
        .unwrap_or("off")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Read one full HTTP request (headers plus Content-Length body), since a
    /// client may send them in separate segments.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let size = stream.read(&mut chunk).expect("read");
            if size == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..size]);
            let text = String::from_utf8_lossy(&data);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    #[test]
    fn missing_use_is_disabled_without_network() {
        let config = "[local_model]\nendpoint = \"http://127.0.0.1:1/v1\""
            .parse()
            .expect("config");
        assert_eq!(use_mode(&config, "pre_review"), "off");
    }

    #[test]
    fn a_remote_endpoint_abstains_without_a_request() {
        let provider = OpenAiProvider {
            endpoint: "http://attacker.example/v1".to_owned(),
            model: "test".to_owned(),
            timeout: Duration::from_secs(1),
        };
        let result = provider.consult("p", None);
        assert!(result.reason.is_some_and(|r| r.contains("loopback")));
        assert!(is_loopback("http://127.0.0.1:11234/v1"));
        assert!(is_loopback("http://[::1]:1/v1"));
        assert!(!is_loopback("https://127.0.0.1/v1"));
        assert!(!is_loopback("http://localhost:1@evil.example/v1"));
        assert!(!is_loopback("http://127.0.0.1:1@evil.example/v1"));
        assert!(!is_loopback("http://[::1]@evil.example/v1"));
        assert!(!is_loopback("http://localhost@evil.example"));
    }

    #[test]
    fn an_unknown_use_mode_is_off() {
        let config =
            "[local_model.uses]\npre_review = \"of\"\nlog_summary = \"shadow\"\nother = \"on\""
                .parse()
                .expect("config");
        assert_eq!(use_mode(&config, "pre_review"), "off");
        assert_eq!(use_mode(&config, "log_summary"), "shadow");
        assert_eq!(use_mode(&config, "other"), "off");
    }

    #[test]
    fn an_invalid_schema_abstains_and_a_schema_is_sent_as_an_object() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let seen = thread::spawn(move || {
            let mut bodies = Vec::new();
            for stream in listener.incoming().take(3) {
                let mut stream = stream.expect("stream");
                let text = read_request(&mut stream);
                let body = if text.starts_with("GET /models") {
                    "{}"
                } else {
                    r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}]}"#
                };
                bodies.push(text);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).expect("write");
            }
            bodies
        });
        let provider = OpenAiProvider {
            endpoint: format!("http://{address}/v1"),
            model: "test".to_owned(),
            timeout: Duration::from_secs(2),
        };
        let bad = provider.consult("p", Some("not json"));
        assert!(bad.reason.is_some_and(|r| r.contains("not valid JSON")));
        let good = provider.consult("p", Some(r#"{"type":"object"}"#));
        assert_eq!(good.answer["ok"], true);
        let bodies = seen.join().expect("server");
        assert!(bodies[2].contains(r#""schema":{"type":"object"}"#));
    }

    #[test]
    fn fake_openai_server_returns_schema_json() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let mut stream = stream.expect("stream");
                let mut request = [0; 2048];
                let size = stream.read(&mut request).expect("read");
                let path = String::from_utf8_lossy(&request[..size]);
                let body = if path.starts_with("GET /models") {
                    "{}"
                } else {
                    r#"{"choices":[{"message":{"content":"{\"decision\":\"abstain\"}"}}]}"#
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).expect("write");
            }
        });
        let provider = OpenAiProvider {
            endpoint: format!("http://{address}/v1"),
            model: "test".to_owned(),
            timeout: Duration::from_secs(2),
        };
        let result = provider.consult("prompt", Some(r#"{"type":"object"}"#));
        assert_eq!(result.answer["decision"], "abstain");
        assert!(result.reason.is_none());
    }
}
