//! A scripted HTTP server on 127.0.0.1 that answers like a provider: for the tests, the
//! self-test and anyone trying the assistant without a model. It answers each request with the
//! next reply of its list, or with what a handler makes of the request.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A request as the server saw it.
#[derive(Clone, Debug, Default)]
pub struct FakeRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl FakeRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The body as JSON (`Null` when it is not).
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct FakeReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

fn sse(events: &[serde_json::Value]) -> String {
    let mut s = String::new();
    for e in events {
        if let Some(t) = e.get("type").and_then(|t| t.as_str()) {
            s.push_str(&format!("event: {t}\n"));
        }
        s.push_str(&format!("data: {e}\n\n"));
    }
    s
}

impl FakeReply {
    pub fn json(body: &str) -> FakeReply {
        FakeReply {
            status: 200,
            content_type: "application/json",
            body: body.into(),
        }
    }

    pub fn error(status: u16, body: &str) -> FakeReply {
        FakeReply {
            status,
            content_type: "application/json",
            body: body.into(),
        }
    }

    fn stream(body: String) -> FakeReply {
        FakeReply {
            status: 200,
            content_type: "text/event-stream",
            body,
        }
    }

    /// An OpenAI-style streamed answer in text, in two pieces.
    pub fn openai_text(text: &str) -> FakeReply {
        let mid = text
            .char_indices()
            .map(|(i, _)| i)
            .nth(text.chars().count() / 2)
            .unwrap_or(0);
        let (a, b) = text.split_at(mid);
        let mut s = String::new();
        for part in [a, b] {
            let e = serde_json::json!({"model": "fake", "choices": [{"index": 0, "delta": {"content": part}}]});
            s.push_str(&format!("data: {e}\n\n"));
        }
        let end = serde_json::json!({"model": "fake", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 3}});
        s.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
        FakeReply::stream(s)
    }

    /// An OpenAI-style streamed call of `name` with `args` (JSON text), the arguments split
    /// over two events.
    pub fn openai_tool(name: &str, args: &str) -> FakeReply {
        let mid = args.len() / 2;
        let mid = (mid..=args.len())
            .find(|&i| args.is_char_boundary(i))
            .unwrap_or(args.len());
        let first = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1",
            "type": "function", "function": {"name": name, "arguments": &args[..mid]}}]}}]});
        let second = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0,
            "function": {"arguments": &args[mid..]}}]}}]});
        let end = serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
        FakeReply::stream(format!(
            "data: {first}\n\ndata: {second}\n\ndata: {end}\n\ndata: [DONE]\n\n"
        ))
    }

    /// An Anthropic-style streamed answer in text.
    pub fn anthropic_text(text: &str) -> FakeReply {
        FakeReply::stream(sse(&[
            serde_json::json!({"type": "message_start", "message": {"model": "fake", "usage": {"input_tokens": 50, "output_tokens": 1}}}),
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            serde_json::json!({"type": "content_block_stop", "index": 0}),
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 12}}),
            serde_json::json!({"type": "message_stop"}),
        ]))
    }

    /// An Anthropic-style streamed answer: a signed thinking block, then a call of `name`.
    pub fn anthropic_tool(name: &str, args: &str) -> FakeReply {
        let mid = args.len() / 2;
        let mid = (mid..=args.len())
            .find(|&i| args.is_char_boundary(i))
            .unwrap_or(args.len());
        FakeReply::stream(sse(&[
            serde_json::json!({"type": "message_start", "message": {"model": "fake", "usage": {"input_tokens": 120, "output_tokens": 1}}}),
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
            serde_json::json!({"type": "content_block_stop", "index": 0}),
            serde_json::json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": name, "input": {}}}),
            serde_json::json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": &args[..mid]}}),
            serde_json::json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": &args[mid..]}}),
            serde_json::json!({"type": "content_block_stop", "index": 1}),
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 30}}),
            serde_json::json!({"type": "message_stop"}),
        ]))
    }
}

type Handler = Box<dyn FnMut(&FakeRequest) -> FakeReply + Send>;

/// The server; it stops when dropped.
pub struct FakeServer {
    /// `http://127.0.0.1:PORT`.
    pub url: String,
    seen: Arc<Mutex<Vec<FakeRequest>>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl FakeServer {
    /// Answers the requests with `replies` in order (an error 500 after the last).
    pub fn start(replies: Vec<FakeReply>) -> io::Result<FakeServer> {
        let mut it = replies.into_iter();
        FakeServer::with_handler(move |_| {
            it.next().unwrap_or_else(|| {
                FakeReply::error(500, r#"{"error":{"message":"no more replies"}}"#)
            })
        })
    }

    /// Answers each request with what `handler` returns for it.
    pub fn with_handler(
        handler: impl FnMut(&FakeRequest) -> FakeReply + Send + 'static,
    ) -> io::Result<FakeServer> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen2, stop2) = (seen.clone(), stop.clone());
        let mut handler: Handler = Box::new(handler);
        std::thread::Builder::new()
            .name("fake-ai-server".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut s) = conn else { continue };
                    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                    let Ok(req) = read_request(&mut s) else {
                        continue;
                    };
                    let reply = handler(&req);
                    seen2.lock().unwrap().push(req);
                    let _ = write_reply(&mut s, &reply);
                }
            })?;
        Ok(FakeServer {
            url: format!("http://127.0.0.1:{port}"),
            seen,
            stop,
            port,
        })
    }

    /// The requests answered so far.
    pub fn requests(&self) -> Vec<FakeRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the accept loop so it sees the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn read_request(s: &mut TcpStream) -> io::Result<FakeRequest> {
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    let mut len = 0usize;
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            break;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let (k, v) = (k.trim().to_string(), v.trim().to_string());
            if k.eq_ignore_ascii_case("content-length") {
                len = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
    }
    let mut body = vec![0; len.min(64 << 20)];
    r.read_exact(&mut body)?;
    Ok(FakeRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn write_reply(s: &mut TcpStream, r: &FakeReply) -> io::Result<()> {
    write!(
        s,
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        r.status,
        r.content_type,
        r.body.len()
    )?;
    s.write_all(r.body.as_bytes())?;
    s.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_replies_in_order_and_records_requests() {
        let server = FakeServer::start(vec![FakeReply::json("{\"a\":1}")]).unwrap();
        let agent = crate::ai::http::agent(true);
        let mut r = agent
            .post(format!("{}/x", server.url))
            .header("x-test", "1")
            .send(&b"{\"q\":2}"[..])
            .unwrap();
        assert_eq!(r.body_mut().read_to_string().unwrap(), "{\"a\":1}");
        let r = agent.get(format!("{}/y", server.url)).call().unwrap();
        assert_eq!(r.status().as_u16(), 500);
        let reqs = server.requests();
        assert_eq!(reqs[0].path, "/x");
        assert_eq!(reqs[0].header("X-Test"), Some("1"));
        assert_eq!(reqs[0].json()["q"], 2);
        assert_eq!(reqs[1].method, "GET");
    }
}
