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

    /// The client timeout for tests that talk to a fake loopback server. A
    /// loaded CI host can stall a thread for seconds; the production
    /// timeout (`timeout_ms`, clamped) is not under test here.
    const FAKE_SERVER_TIMEOUT: Duration = Duration::from_secs(30);

    /// A fake OpenAI-compatible server for `requests` connections that reads
    /// each whole request (`read_request`) before it replies, answering the
    /// chat request (not the health check) after `delay`.
    /// Replying after a partial read would close the connection while the
    /// client is still sending, which the client reads as a failed request.
    fn fake_openai_server(
        requests: usize,
        content: &'static str,
        delay: Duration,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = thread::spawn(move || {
            let mut seen = Vec::new();
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.expect("stream");
                let text = read_request(&mut stream);
                let body = if text.starts_with("GET ") {
                    "{}".to_owned()
                } else {
                    thread::sleep(delay);
                    json!({"choices": [{"message": {"content": content}}]}).to_string()
                };
                seen.push(text);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).expect("write");
            }
            seen
        });
        (format!("http://{address}/v1"), server)
    }

    #[test]
    fn fake_openai_server_returns_schema_json() {
        let (endpoint, server) = fake_openai_server(2, r#"{"decision":"abstain"}"#, Duration::ZERO);
        let provider = OpenAiProvider {
            endpoint,
            model: "test".to_owned(),
            timeout: FAKE_SERVER_TIMEOUT,
        };
        let result = provider.consult("prompt", Some(r#"{"type":"object"}"#));
        assert_eq!(
            result.answer["decision"], "abstain",
            "abstained instead: {:?}",
            result.reason
        );
        assert!(result.reason.is_none());
        let seen = server.join().expect("server");
        assert!(
            seen[1].contains(r#""schema":{"type":"object"}"#),
            "{:?}",
            seen[1]
        );
    }

    #[test]
    fn a_reply_slower_than_the_old_two_second_timeout_still_answers() {
        // The flake this guards: a host stalled past the 2 s the test once
        // allowed read as a failed request: an abstention (`answer` is
        // `{"abstain": true, "reason": ...}`), not the model's answer.
        let (endpoint, server) =
            fake_openai_server(2, r#"{"decision":"abstain"}"#, Duration::from_millis(2100));
        let provider = OpenAiProvider {
            endpoint,
            model: "test".to_owned(),
            timeout: FAKE_SERVER_TIMEOUT,
        };
        let result = provider.consult("prompt", None);
        assert_eq!(
            result.answer["decision"], "abstain",
            "abstained instead: {:?}",
            result.reason
        );
        assert!(result.latency_ms >= 2100, "{} ms", result.latency_ms);
        server.join().expect("server");
    }

    #[test]
    fn a_request_arriving_in_pieces_is_read_whole() {
        // A single read() can return the headers before the body, and a body
        // larger than one read buffer arrives over several reads; the fake
        // server must not reply until all of it is in.
        let (endpoint, server) = fake_openai_server(1, "{}", Duration::ZERO);
        let address = endpoint
            .trim_start_matches("http://")
            .trim_end_matches("/v1")
            .to_owned();
        let body = "x".repeat(8192);
        let mut stream = std::net::TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .expect("headers");
        stream.flush().expect("flush");
        for piece in body.as_bytes().chunks(3000) {
            thread::sleep(Duration::from_millis(50));
            stream.write_all(piece).expect("body");
            stream.flush().expect("flush");
        }
        let mut reply = String::new();
        stream.read_to_string(&mut reply).expect("reply");
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply:?}");
        let seen = server.join().expect("server");
        assert!(
            seen[0].ends_with(&format!("\r\n\r\n{body}")),
            "read {} bytes",
            seen[0].len()
        );
    }
}
