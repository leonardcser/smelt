//! A local model server that streams scripted replies at a set pace.
//!
//! It answers only turns, which carry tools. Side requests, such as the one
//! that names the session, get a short reply at once.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// What the model does with one turn request.
#[derive(Clone)]
pub enum Reply {
    /// Accept the request and send nothing, as a model that is still thinking.
    Silent,
    /// Stream `words` numbered words at `rate` words per second, in chunks
    /// of uneven size at uneven times, as providers send them.
    /// Numbers continue from `first`.
    Text {
        first: usize,
        words: usize,
        rate: f64,
    },
    /// Call the shell once with `command`.
    Shell { command: String },
}

/// Moments the server saw, in order. For words sent, by word number.
pub type Sent = Arc<Mutex<Vec<Instant>>>;

pub struct Model {
    pub port: u16,
    pub sent: Sent,
    /// When each turn request arrived.
    pub requests: Sent,
    replies: Arc<Mutex<Replies>>,
}

/// Queued replies and how many turns ended without one.
#[derive(Default)]
struct Replies {
    queue: VecDeque<Reply>,
    ended: usize,
}

/// What the model says to end turn `index`, once no reply is queued.
pub fn ending(index: usize) -> String {
    format!("bench-turn-{index}-done")
}

impl Model {
    pub fn start(replies: impl IntoIterator<Item = Reply>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let model = Self {
            port: listener.local_addr()?.port(),
            sent: Sent::default(),
            requests: Sent::default(),
            replies: Arc::new(Mutex::new(Replies {
                queue: replies.into_iter().collect(),
                ended: 0,
            })),
        };
        let (sent, requests, replies) = (
            Arc::clone(&model.sent),
            Arc::clone(&model.requests),
            Arc::clone(&model.replies),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (sent, requests, replies) = (
                    Arc::clone(&sent),
                    Arc::clone(&requests),
                    Arc::clone(&replies),
                );
                std::thread::spawn(move || {
                    // The client hangs up when a scenario ends mid-reply.
                    let _ = serve(stream, &sent, &requests, &replies);
                });
            }
        });
        Ok(model)
    }

    /// Queue the reply to the next turn request.
    pub fn push(&self, reply: Reply) {
        self.replies.lock().unwrap().queue.push_back(reply);
    }
}

fn serve(
    stream: TcpStream,
    sent: &Sent,
    requests: &Sent,
    replies: &Mutex<Replies>,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    loop {
        let mut length = 0;
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(value) = header.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let request: Value = serde_json::from_slice(&body).unwrap_or_default();
        let is_turn = request["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty());
        if !line.starts_with("POST") || !is_turn {
            let text = r#"{"title": "Benchmark session", "slug": "benchmark-session"}"#;
            if request["stream"] == true {
                start_stream(&mut out)?;
                send(&mut out, json!({ "content": text }), None)?;
                end_stream(&mut out)?;
            } else {
                let body =
                    json!({ "id": "side", "object": "chat.completion", "data": [], "choices": [{
                    "index": 0, "finish_reason": "stop",
                    "message": { "role": "assistant", "content": text },
                }] })
                    .to_string();
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )?;
            }
            continue;
        }
        requests.lock().unwrap().push(Instant::now());
        let reply = replies.lock().unwrap().queue.pop_front();
        start_stream(&mut out)?;
        match reply {
            Some(Reply::Silent) => {
                std::thread::sleep(Duration::from_secs(600));
                return Ok(());
            }
            Some(Reply::Text { first, words, rate }) => {
                stream_words(&mut out, sent, first, words, rate)?;
                finish(&mut out, "stop")?;
            }
            Some(Reply::Shell { command }) => {
                let call = json!([{ "index": 0, "id": format!("call_{}", requests.lock().unwrap().len()), "type": "function", "function": {
                    "name": "bash", "arguments": json!({ "command": command }).to_string(),
                } }]);
                send(&mut out, json!({ "tool_calls": call }), None)?;
                finish(&mut out, "tool_calls")?;
            }
            None => {
                let index = {
                    let mut replies = replies.lock().unwrap();
                    replies.ended += 1;
                    replies.ended - 1
                };
                send(&mut out, json!({ "content": ending(index) }), None)?;
                finish(&mut out, "stop")?;
            }
        }
        end_stream(&mut out)?;
    }
}

fn stream_words(
    out: &mut TcpStream,
    sent: &Sent,
    first: usize,
    words: usize,
    rate: f64,
) -> std::io::Result<()> {
    let started = Instant::now();
    let mut rng = 0x5eed_u64;
    let mut next = 0;
    while next < words {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        // Mostly a few words, sometimes a dozen after a pause.
        let chunk = [1, 2, 3, 3, 4, 5, 8, 12][(rng % 8) as usize].min(words - next);
        // A chunk leaves once its last word is due, so the rate holds.
        let due = started + Duration::from_secs_f64((next + chunk) as f64 / rate);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let text: String = (next..next + chunk)
            .map(|index| word(first + index))
            .collect();
        sent.lock()
            .unwrap()
            .extend(std::iter::repeat_n(Instant::now(), chunk));
        send(out, json!({ "content": text }), None)?;
        next += chunk;
    }
    Ok(())
}

/// Word `index` of the reply, with the markdown around it. Each word carries
/// its number, so a frame shows how far the reply has come.
fn word(index: usize) -> String {
    const TEXT: [&str; 8] = ["mod", "is", "a", "parse", "of", "row", "ui", "go"];
    let text = format!("{}{index:06} ", TEXT[(index * 5) % TEXT.len()]);
    match index % 240 {
        0 => format!("\n\n## {text}\n\n"),
        // Lists of short items, one with inline code.
        90 | 100 | 110 => format!("\n- {text}"),
        95 | 105 => format!("`{}` ", text.trim_end()),
        120 => format!("\n\n{text}"),
        // A code block of short lines, which the UI highlights.
        160 => format!("\n\n```rust\nlet value = \"{text}\";\n"),
        i @ 161..=199 if i % 8 == 0 => format!("\nfn step() -> usize {{ 7 }} // {text}"),
        200 => format!("\n```\n\n{text}"),
        _ => text,
    }
}

fn start_stream(out: &mut TcpStream) -> std::io::Result<()> {
    out.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
    )
}

fn end_stream(out: &mut TcpStream) -> std::io::Result<()> {
    chunk(out, "data: [DONE]\n\n")?;
    out.write_all(b"0\r\n\r\n")
}

fn finish(out: &mut TcpStream, reason: &str) -> std::io::Result<()> {
    send(out, json!({}), Some(reason))
}

fn send(out: &mut TcpStream, delta: Value, finish: Option<&str>) -> std::io::Result<()> {
    let event = json!({ "id": "turn", "object": "chat.completion.chunk", "model": "bench",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] });
    chunk(out, &format!("data: {event}\n\n"))
}

fn chunk(out: &mut TcpStream, data: &str) -> std::io::Result<()> {
    out.write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())
}
