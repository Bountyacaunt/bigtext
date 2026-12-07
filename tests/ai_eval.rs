//! The assistant's eval: questions about four generated files (a plain log, an nginx access log,
//! JSON Lines and a CSV table) whose right answers are known, asked to a real model.
//!
//! `cases_are_right` (always run) checks the cases themselves: a scripted "perfect" model makes
//! each case's right call through the whole loop and must get the expected count.
//!
//! `eval` (ignored) asks a real model and prints a table row for the model compatibility table:
//!
//! ```text
//! BIGTEXT_EVAL_PROVIDER=ollama BIGTEXT_EVAL_MODEL=qwen3:8b \
//!   cargo test --release --test ai_eval -- --ignored --nocapture
//! ```
//!
//! Also `BIGTEXT_EVAL_URL` (another address), `BIGTEXT_EVAL_TOOLS=0` (one step as JSON, for models
//! without tool calling), `BIGTEXT_EVAL_STEPS` (1 to 8, default 8) and `BIGTEXT_EVAL_ONLY` (only
//! the cases whose question contains this text). The key comes from the provider's environment
//! variable (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, … or `BIGTEXT_AI_KEY`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use bigtext::ai::agent::{drive, Config, Session};
use bigtext::ai::fake::{FakeReply, FakeServer};
use bigtext::ai::profile::Profile;
use bigtext::ai::tools::{self, Call, Output};
use bigtext::ai::{preset, Protocol, Provider};
use bigtext::file::{OpenMode, Source};
use bigtext::jobs::CancelToken;
use bigtext::text::TextBuf;

/// One question.
struct Case {
    file: &'static str,
    question: &'static str,
    /// Any of these tools is a right first step.
    tools: &'static [&'static str],
    /// The count a right step finds (its result's `n`), when the question has one.
    n: Option<u64>,
    /// Another right count, when the question can be read two ways.
    n_alt: Option<u64>,
    /// A right call: (tool, arguments), for `cases_are_right`.
    oracle: (&'static str, Value),
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

fn time(base_h: u64, s: u64) -> String {
    let t = base_h * 3600 + s;
    format!(
        "2024-05-01 {:02}:{:02}:{:02}",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

/// Ground truth of the generated files.
#[derive(Default)]
struct Truth {
    errors: u64,
    warns: u64,
    db_timeouts: u64,
    slow_2s: u64,
    errors_5_to_10: u64,
    request_123: u64,
    user_42: u64,
    not_info: u64,
    pay_500: u64,
    five_xx: u64,
    posts: u64,
    not_found: u64,
    from_ip: u64,
    slow_requests: u64,
    from_ip_first_5_min: u64,
    ev_errors: u64,
    ev_slow: u64,
    ev_user_7: u64,
    ev_error_503: u64,
    tashkent_over_30: u64,
    empty_amount: u64,
    anns: u64,
    tashkent: u64,
}

fn write_files(dir: &Path) -> Truth {
    let mut t = Truth::default();
    // app.log: one line a second from 10:00:00, a pause of three minutes after line 600.
    let mut log = String::new();
    for i in 0..1000u64 {
        let s = i + if i >= 600 { 180 } else { 0 };
        let at = time(10, s);
        let rid = format!("r-{}", i % 150 + 100);
        let user = i % 50;
        let (line, extra) = if i % 37 == 5 {
            t.errors += 1;
            t.db_timeouts += 1;
            if (300..600).contains(&s) {
                t.errors_5_to_10 += 1;
            }
            (
                format!(
                    "{at} ERROR db timeout after {} ms request_id={rid} user={user}",
                    5000 + i
                ),
                None,
            )
        } else if i % 53 == 7 {
            t.errors += 1;
            if (300..600).contains(&s) {
                t.errors_5_to_10 += 1;
            }
            (
                format!("{at} ERROR payment failed request_id={rid} user={user}"),
                Some("java.lang.IllegalStateException: card declined\n\tat pay.Service.charge(Service.java:42)"),
            )
        } else if i % 10 == 3 {
            t.warns += 1;
            let ms = 800 + (i * 37) % 3000;
            if ms > 2000 {
                t.slow_2s += 1;
            }
            (
                format!("{at} WARN slow query took {ms} ms request_id={rid} user={user}"),
                None,
            )
        } else if i % 7 == 0 {
            (format!("{at} DEBUG cache hit key=k{}", i % 13), None)
        } else {
            let ms = (i * 97) % 2500;
            if ms > 2000 {
                t.slow_2s += 1;
            }
            (
                format!("{at} INFO request done took {ms} ms request_id={rid} user={user}"),
                None,
            )
        };
        if line.contains("request_id=r-123 ") {
            t.request_123 += 1;
        }
        if line.ends_with(" user=42") {
            t.user_42 += 1;
        }
        if !line.contains("INFO") {
            t.not_info += 1;
        }
        log.push_str(&line);
        log.push('\n');
        if let Some(x) = extra {
            log.push_str(x);
            log.push('\n');
            t.not_info += 2;
        }
    }
    std::fs::write(dir.join("app.log"), log).unwrap();

    // access.log: nginx combined format with $request_time after it.
    let ips = [
        "10.0.0.5",
        "10.0.0.5",
        "10.0.0.5",
        "192.168.1.20",
        "192.168.1.21",
        "172.16.0.9",
        "10.0.0.5",
        "203.0.113.7",
    ];
    let paths = ["/api/pay", "/api/users", "/index.html", "/api/search"];
    let mut acc = String::new();
    let mut rng = Rng(7);
    for i in 0..600u64 {
        let ip = ips[rng.next(ips.len() as u64) as usize];
        let path = paths[(i % 4) as usize];
        let method = if i % 5 == 0 { "POST" } else { "GET" };
        let status = if path == "/api/pay" && i % 11 == 0 {
            500
        } else if i % 29 == 0 {
            503
        } else if path == "/index.html" && i % 17 == 2 {
            404
        } else {
            200
        };
        let rt = (i * 13 % 300) as f64 / 100.0;
        let (m, s) = (i / 60, i % 60);
        if status == 500 && path == "/api/pay" {
            t.pay_500 += 1;
        }
        if status >= 500 {
            t.five_xx += 1;
        }
        if method == "POST" {
            t.posts += 1;
        }
        if status == 404 {
            t.not_found += 1;
        }
        if ip == "10.0.0.5" {
            t.from_ip += 1;
            if i < 300 {
                t.from_ip_first_5_min += 1;
            }
        }
        if rt > 2.0 {
            t.slow_requests += 1;
        }
        acc.push_str(&format!(
            "{ip} - - [01/May/2024:10:{m:02}:{s:02} +0000] \"{method} {path} HTTP/1.1\" {status} {} \"-\" \"curl/8.0\" {rt:.2}\n",
            200 + i % 700
        ));
    }
    std::fs::write(dir.join("access.log"), acc).unwrap();

    // events.jsonl
    let mut ev = String::new();
    let msgs = [
        "login ok",
        "cart updated",
        "payment declined",
        "search done",
        "profile saved",
    ];
    for i in 0..500u64 {
        let level = if i % 19 == 4 {
            "error"
        } else if i % 8 == 1 {
            "warn"
        } else {
            "info"
        };
        let status = if level == "error" && i % 2 == 0 {
            503
        } else if level == "error" {
            500
        } else {
            200
        };
        let d = (i * 71) % 900;
        let uid = i % 20;
        if level == "error" {
            t.ev_errors += 1;
            if status == 503 {
                t.ev_error_503 += 1;
            }
        }
        if d > 500 {
            t.ev_slow += 1;
        }
        if uid == 7 {
            t.ev_user_7 += 1;
        }
        let (m, s) = (i / 60, i % 60);
        ev.push_str(&format!(
            "{}\n",
            json!({"time": format!("2024-05-01T10:{m:02}:{s:02}Z"), "level": level, "msg": msgs[(i % 5) as usize],
                "user": {"id": uid}, "duration_ms": d, "status": status})
        ));
    }
    std::fs::write(dir.join("events.jsonl"), ev).unwrap();

    // people.csv
    let names = ["Ann", "Bob", "Dilnoza", "Sardor", "Kamola", "Timur", "Lola"];
    let cities = ["Tashkent", "Samarkand", "Bukhara", "Tashkent", "Namangan"];
    let mut csv = String::from("name,city,age,amount\n");
    let mut rng = Rng(11);
    for i in 0..300u64 {
        let name = names[rng.next(names.len() as u64) as usize];
        let city = cities[rng.next(cities.len() as u64) as usize];
        let age = 18 + rng.next(53);
        let amount = if i % 23 == 0 {
            String::new()
        } else {
            format!("{}.{:02}", rng.next(500), rng.next(100))
        };
        if city == "Tashkent" {
            t.tashkent += 1;
            if age > 30 {
                t.tashkent_over_30 += 1;
            }
        }
        if amount.is_empty() {
            t.empty_amount += 1;
        }
        if name == "Ann" {
            t.anns += 1;
        }
        csv.push_str(&format!("{name},{city},{age},{amount}\n"));
    }
    std::fs::write(dir.join("people.csv"), csv).unwrap();
    t
}

fn cases(t: &Truth) -> Vec<Case> {
    let c = |file, question, tools, n, oracle| Case {
        file,
        question,
        tools,
        n,
        n_alt: None,
        oracle,
    };
    let search = &["find_all", "filter_lines", "count"][..];
    let fields = &["field_query", "filter_lines", "find_all", "count"][..];
    let table = &["table_rows", "find_all", "filter_lines", "count"][..];
    // key=value pairs in a plain log are logfmt fields too.
    let keyed = &["find_all", "filter_lines", "count", "field_query"][..];
    let table_count = &[
        "table_rows",
        "group_by",
        "find_all",
        "filter_lines",
        "count",
    ][..];
    let mut v = vec![
        c(
            "app.log",
            "Find all errors",
            &["levels", "find_all", "filter_lines", "count"],
            Some(t.errors),
            ("levels", json!({"levels": ["error"]})),
        ),
        c(
            "app.log",
            "How many warnings are there?",
            &["levels", "count", "find_all", "filter_lines"],
            Some(t.warns),
            ("levels", json!({"levels": ["warn"]})),
        ),
        c(
            "app.log",
            "Show the lines with db timeout",
            search,
            Some(t.db_timeouts),
            ("filter_lines", json!({"pattern": "db timeout"})),
        ),
        c(
            "app.log",
            "Requests that took more than 2 seconds",
            search,
            Some(t.slow_2s),
            (
                "filter_lines",
                json!({"pattern": "took ([2-9]\\d{3}|\\d{5,}) ms", "regex": true}),
            ),
        ),
        c(
            "app.log",
            "Errors between 10:05:00 and 10:09:59",
            &["levels", "find_all", "filter_lines", "count"],
            Some(t.errors_5_to_10),
            (
                "levels",
                json!({"levels": ["error"], "from": "10:05:00", "to": "10:09:59"}),
            ),
        ),
        c(
            "app.log",
            "What happened in request r-123?",
            keyed,
            Some(t.request_123),
            (
                "filter_lines",
                json!({"pattern": "request_id=r-123", "whole_word": true}),
            ),
        ),
        c(
            "app.log",
            "How many lines are from user 42?",
            keyed,
            Some(t.user_42),
            ("count", json!({"pattern": "user=42", "whole_word": true})),
        ),
        c(
            "app.log",
            "How many lines are not INFO lines?",
            search,
            Some(t.not_info),
            ("count", json!({"pattern": "INFO", "invert": true})),
        ),
        c(
            "app.log",
            "Which messages repeat most?",
            &["message_patterns"],
            None,
            ("message_patterns", json!({})),
        ),
        c(
            "app.log",
            "When did the logging stop for a while?",
            &["time_gaps", "histogram"],
            None,
            ("time_gaps", json!({"min": "1m"})),
        ),
        c(
            "app.log",
            "Show the stack traces",
            &["find_all", "filter_lines", "levels"],
            None,
            ("filter_lines", json!({"pattern": "^\\tat ", "regex": true})),
        ),
        c(
            "app.log",
            "How are the errors spread over time?",
            &["histogram", "levels"],
            None,
            ("histogram", json!({"pattern": "ERROR"})),
        ),
        c(
            "access.log",
            "500 responses to /api/pay",
            fields,
            Some(t.pay_500),
            (
                "field_query",
                json!({"query": ".status == 500 and .url == \"/api/pay\""}),
            ),
        ),
        c(
            "access.log",
            "All 5xx errors",
            fields,
            Some(t.five_xx),
            ("field_query", json!({"query": ".status >= 500"})),
        ),
        c(
            "access.log",
            "How many POST requests?",
            fields,
            Some(t.posts),
            ("field_query", json!({"query": ".method == \"POST\""})),
        ),
        c(
            "access.log",
            "How many 404 responses?",
            fields,
            Some(t.not_found),
            ("field_query", json!({"query": ".status == 404"})),
        ),
        c(
            "access.log",
            "Requests from 10.0.0.5",
            fields,
            Some(t.from_ip),
            ("field_query", json!({"query": ".client == \"10.0.0.5\""})),
        ),
        c(
            "access.log",
            "Requests slower than 2 seconds",
            fields,
            Some(t.slow_requests),
            ("field_query", json!({"query": ".request_time > 2"})),
        ),
        c(
            "access.log",
            "Requests from 10.0.0.5 in the first five minutes (10:00:00 to 10:04:59)",
            fields,
            Some(t.from_ip_first_5_min),
            (
                "field_query",
                json!({"query": ".client == \"10.0.0.5\"", "from": "2024-05-01 10:00:00", "to": "2024-05-01 10:04:59"}),
            ),
        ),
        c(
            "access.log",
            "Which IP addresses make the most requests?",
            &["top_values", "extract_values"],
            None,
            ("top_values", json!({"field": "client"})),
        ),
        c(
            "access.log",
            "What are the most requested URLs?",
            &["top_values", "extract_values"],
            None,
            ("top_values", json!({"field": "url"})),
        ),
        c(
            "events.jsonl",
            "Error events",
            &["field_query", "levels", "filter_lines", "count", "find_all"],
            Some(t.ev_errors),
            ("field_query", json!({"query": ".level == \"error\""})),
        ),
        c(
            "events.jsonl",
            "Events that took more than 500 ms",
            fields,
            Some(t.ev_slow),
            ("field_query", json!({"query": ".duration_ms > 500"})),
        ),
        c(
            "events.jsonl",
            "Events of user 7",
            fields,
            Some(t.ev_user_7),
            ("field_query", json!({"query": ".user.id == 7"})),
        ),
        c(
            "events.jsonl",
            "Error events with status 503",
            fields,
            Some(t.ev_error_503),
            (
                "field_query",
                json!({"query": ".level == \"error\" and .status == 503"}),
            ),
        ),
        c(
            "events.jsonl",
            "What are the most common messages?",
            &["top_values", "message_patterns", "extract_values"],
            None,
            ("top_values", json!({"field": "msg"})),
        ),
        c(
            "people.csv",
            "People from Tashkent older than 30",
            table,
            Some(t.tashkent_over_30),
            (
                "table_rows",
                json!({"conditions": [{"column": "city", "op": "is", "value": "Tashkent"}, {"column": "age", "op": "greater", "value": "30"}]}),
            ),
        ),
        c(
            "people.csv",
            "Rows where the amount is empty",
            table,
            Some(t.empty_amount),
            (
                "table_rows",
                json!({"conditions": [{"column": "amount", "op": "empty"}]}),
            ),
        ),
        c(
            "people.csv",
            "How many people are named Ann?",
            table_count,
            Some(t.anns),
            (
                "table_rows",
                json!({"conditions": [{"column": "name", "op": "is", "value": "Ann"}]}),
            ),
        ),
        c(
            "people.csv",
            "What is the average age?",
            &["column_stats"],
            None,
            ("column_stats", json!({"column": "age"})),
        ),
        c(
            "people.csv",
            "How many people live in each city?",
            &["group_by", "top_values"],
            None,
            ("group_by", json!({"column": "city"})),
        ),
        c(
            "people.csv",
            "Total amount by city",
            &["group_by"],
            None,
            (
                "group_by",
                json!({"column": "city", "sum_column": "amount"}),
            ),
        ),
        c(
            "people.csv",
            "Replace Tashkent with Toshkent",
            &["replace_all"],
            Some(t.tashkent),
            (
                "replace_all",
                json!({"pattern": "Tashkent", "replacement": "Toshkent"}),
            ),
        ),
    ];
    // "db timeout after 5000 ms" took more than 2 seconds too.
    for case in &mut v {
        if case.question == "Requests that took more than 2 seconds" {
            case.n_alt = Some(t.slow_2s + t.db_timeouts);
        }
    }
    v
}

fn open(path: &Path) -> TextBuf {
    let src = Source::open(path, OpenMode::Auto).unwrap();
    let n = src.len().min(1 << 20);
    let det = bigtext::encoding::detect(&src.read(0..n).unwrap(), n == src.len());
    let src = Arc::new(src);
    let idx = bigtext::index::build_blocking(&src, det.codec);
    let mut b = TextBuf::new(src, idx, det.codec);
    b.blocking = true;
    b
}

/// One case's outcome.
struct Score {
    first_valid: bool,
    right_tool: bool,
    right_count: Option<bool>,
    answered: bool,
    steps: usize,
    tokens: u64,
    secs: f64,
    note: String,
}

fn ask(p: &Provider, cfg: &Config, dir: &Path, case: &Case) -> Score {
    let path = dir.join(case.file);
    let buf = open(&path);
    let cancel = CancelToken::new();
    let profile = Profile::build(&buf, case.file, &cancel).to_json(&mut |s| s.to_string());
    let mut session = Session::new(cfg.clone());
    let mut id = |s: &str| s.to_string();
    let mut run = |c: &Call| -> Result<Output, String> {
        tools::run(
            &mut tools::Run {
                buf: &buf,
                cancel: &cancel,
                name: case.file,
                selection: None,
                bookmarks: &[],
                notes: &[],
                redact: &mut id,
            },
            c,
        )
    };
    let t0 = Instant::now();
    let r = drive(
        &mut session,
        p,
        case.question,
        Some(&profile),
        &mut run,
        &cancel,
        &mut |_| {},
    );
    let secs = t0.elapsed().as_secs_f64();
    let tokens = session.usage.total_input() + session.usage.output;
    match r {
        Err(e) => Score {
            first_valid: false,
            right_tool: false,
            right_count: case.n.map(|_| false),
            answered: false,
            steps: 0,
            tokens,
            secs,
            note: e.user_text(),
        },
        Ok((answer, done)) => {
            let first = done.first();
            let first_valid = first.is_some_and(|d| d.step.call.is_ok());
            let first_ok = done.iter().find(|d| d.step.call.is_ok());
            let right_tool = first_ok.is_some_and(|d| case.tools.contains(&d.step.name.as_str()));
            let counts: Vec<u64> = done.iter().filter_map(|d| d.output.as_ref()?.n).collect();
            // A step found it, or the answer says it (a group's rows, a sum of two counts).
            let said = numbers(&answer);
            let right = |n: u64| counts.contains(&n) || said.contains(&n);
            let right_count = case.n.map(|n| right(n) || case.n_alt.is_some_and(right));
            let note = done
                .iter()
                .map(|d| format!("{} {}", d.step.name, d.step.input))
                .collect::<Vec<_>>()
                .join(" | ");
            Score {
                first_valid,
                right_tool,
                right_count,
                answered: !answer.trim().is_empty(),
                steps: done.len(),
                tokens,
                secs,
                note: format!("{note} => counts {counts:?}"),
            }
        }
    }
}

/// The whole numbers in a text ("1,204" too), not the line links (L123).
fn numbers(text: &str) -> Vec<u64> {
    let c: Vec<char> = format!(" {text} ").chars().collect();
    // "1,204" → "1204".
    let b: Vec<char> = c
        .windows(3)
        .filter(|w| !(w[1] == ',' && w[0].is_ascii_digit() && w[2].is_ascii_digit()))
        .map(|w| w[1])
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let j = (i..b.len())
                .find(|&k| !b[k].is_ascii_digit())
                .unwrap_or(b.len());
            if !(i > 0 && b[i - 1] == 'L') {
                if let Ok(n) = b[i..j].iter().collect::<String>().parse() {
                    out.push(n);
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

#[test]
fn numbers_in_answers() {
    assert_eq!(
        numbers("Ann has 47 rows; 1,204 lines (L12, L1,300)."),
        vec![47, 1204]
    );
    assert_eq!(numbers("47"), vec![47]);
}

/// A model that makes each case's right call, then answers.
fn oracle_server(calls: Arc<Mutex<Vec<(String, Value)>>>) -> FakeServer {
    let mut turn = 0usize;
    FakeServer::with_handler(move |_| {
        turn += 1;
        if turn % 2 == 1 {
            let (name, args) = calls.lock().unwrap().remove(0);
            FakeReply::openai_tool(&name, &args.to_string())
        } else {
            FakeReply::openai_text("Done.")
        }
    })
    .unwrap()
}

#[test]
fn cases_are_right() {
    let dir = tempfile::tempdir().unwrap();
    let truth = write_files(dir.path());
    let cases = cases(&truth);
    assert!(cases.len() >= 30, "{} cases", cases.len());
    let calls = Arc::new(Mutex::new(
        cases
            .iter()
            .map(|c| (c.oracle.0.to_string(), c.oracle.1.clone()))
            .collect::<Vec<_>>(),
    ));
    let server = oracle_server(calls);
    let p = Provider {
        id: "custom".into(),
        protocol: Protocol::OpenAi,
        url: server.url.clone(),
        model: "oracle".into(),
        key: None,
        workspace: String::new(),
    };
    let cfg = Config::default();
    for case in &cases {
        assert!(
            case.tools.contains(&case.oracle.0),
            "{}: the oracle's tool is not a right one",
            case.question
        );
        let s = ask(&p, &cfg, dir.path(), case);
        assert!(
            s.first_valid && s.right_tool && s.answered,
            "{}: {}",
            case.question,
            s.note
        );
        if let Some(ok) = s.right_count {
            assert!(
                ok,
                "{}: expected {:?}, got {}",
                case.question, case.n, s.note
            );
        }
    }
    // The data have what the questions are about.
    assert!(
        truth.errors > 20 && truth.errors_5_to_10 > 0 && truth.slow_2s > 0 && truth.pay_500 > 0
    );
    assert!(truth.ev_error_503 > 0 && truth.tashkent_over_30 > 0 && truth.empty_amount > 0);
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

#[test]
#[ignore]
fn eval() {
    let id = env("BIGTEXT_EVAL_PROVIDER")
        .expect("set BIGTEXT_EVAL_PROVIDER (anthropic, openai, ollama, …)");
    let pr = preset(&id).expect("unknown provider");
    let mut p = Provider::from_preset(pr);
    if let Some(m) = env("BIGTEXT_EVAL_MODEL") {
        p.model = m;
    }
    if let Some(u) = env("BIGTEXT_EVAL_URL") {
        p.url = u;
    }
    p.key = bigtext::ai::keys::from_env(pr).map(|k| k.0);
    p.check().expect("provider not set up");
    let tools = env("BIGTEXT_EVAL_TOOLS").map(|v| v != "0").unwrap_or(true);
    let steps = env("BIGTEXT_EVAL_STEPS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(8usize)
        .clamp(1, 8);
    let cfg = Config {
        tools,
        max_steps: steps,
        effort: (p.protocol == Protocol::Anthropic).then_some(bigtext::ai::chat::Effort::Low),
        ..Config::default()
    };
    let only = env("BIGTEXT_EVAL_ONLY");
    let dir: PathBuf = std::env::temp_dir().join("bigtext-ai-eval");
    std::fs::create_dir_all(&dir).unwrap();
    let truth = write_files(&dir);
    let cases: Vec<Case> = cases(&truth)
        .into_iter()
        .filter(|c| {
            only.as_ref()
                .is_none_or(|o| c.question.contains(o.as_str()))
        })
        .collect();
    let mut scores = Vec::new();
    for case in &cases {
        let s = ask(&p, &cfg, &dir, case);
        println!(
            "{} {} | valid {} tool {} count {} | {} steps {:.1} s {} tokens | {}",
            case.file,
            case.question,
            s.first_valid,
            s.right_tool,
            s.right_count.map(|b| b.to_string()).unwrap_or("-".into()),
            s.steps,
            s.secs,
            s.tokens,
            s.note
        );
        scores.push(s);
    }
    let n = scores.len().max(1) as f64;
    let pct = |k: usize, of: usize| {
        if of == 0 {
            0.0
        } else {
            100.0 * k as f64 / of as f64
        }
    };
    let counted: Vec<bool> = scores.iter().filter_map(|s| s.right_count).collect();
    println!(
        "\n| {} | {} | {} | {:.0} % | {:.0} % | {:.0} % | {:.0} % | {:.1} s | {:.0} |",
        p.model,
        if tools { "tools" } else { "JSON" },
        steps,
        pct(
            scores.iter().filter(|s| s.first_valid).count(),
            scores.len()
        ),
        pct(scores.iter().filter(|s| s.right_tool).count(), scores.len()),
        pct(counted.iter().filter(|b| **b).count(), counted.len()),
        pct(scores.iter().filter(|s| s.answered).count(), scores.len()),
        scores.iter().map(|s| s.secs).sum::<f64>() / n,
        scores.iter().map(|s| s.tokens as f64).sum::<f64>() / n,
    );
    println!("| model | mode | steps | valid first step | right tool | right count | answered | time per question | tokens per question |");
}
