//! Smart alerts on a followed log: what no single pattern says, from the lines added since the
//! last look — a surge of error lines (more than N in M minutes), a message pattern the log has
//! not had before, and web requests slower than a limit.
//!
//! Each rule is built not to repeat itself: a surge signals once and again only after the
//! errors fell to half the limit; a pattern is new once, measured against the templates of the
//! last part of the log before the alerts started; a slow request is a line each, which the
//! notifications gather like other alerts.

use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io;

use crate::filter;
use crate::jobs::CancelToken;
use crate::lines::LineReader;
use crate::logformat::{self, Format, Split, Splitter};
use crate::loglevel::Level;
use crate::patterns;
use crate::text::TextBuf;

/// The part of the log before the alerts whose message patterns are known.
const LEARN_BYTES: u64 = 32 << 20;
/// Bytes of a line looked at, and kept as its text.
const LINE_MAX: usize = 2000;
/// Message patterns remembered; past this, none is new.
const KNOWN_MAX: usize = 200_000;
/// Error times remembered for a surge.
const TIMES_MAX: usize = 1_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rules {
    /// More than `.0` error lines within `.1` minutes.
    pub surge: Option<(u32, u32)>,
    /// A message pattern the log has not had; `true`: only on warning and error lines.
    pub new_patterns: Option<bool>,
    /// A request slower than this many seconds.
    pub slow: Option<f64>,
}

impl Rules {
    pub fn any(&self) -> bool {
        self.surge.is_some() || self.new_patterns.is_some() || self.slow.is_some()
    }

    /// As one line: `surge=20/5;new=1;slow=2.5` (the rules that are on).
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some((n, m)) = self.surge {
            parts.push(format!("surge={n}/{m}"));
        }
        if let Some(serious) = self.new_patterns {
            parts.push(format!("new={}", serious as u8));
        }
        if let Some(s) = self.slow {
            parts.push(format!("slow={s}"));
        }
        parts.join(";")
    }

    pub fn parse(s: &str) -> Rules {
        let mut r = Rules::default();
        for part in s.split(';') {
            match part.split_once('=') {
                Some(("surge", v)) => {
                    if let Some((n, m)) = v.split_once('/') {
                        if let (Ok(n), Ok(m)) = (n.parse(), m.parse()) {
                            if n > 0 && m > 0 {
                                r.surge = Some((n, m));
                            }
                        }
                    }
                }
                Some(("new", v)) => r.new_patterns = Some(v == "1"),
                Some(("slow", v)) => {
                    r.slow = v.parse().ok().filter(|s: &f64| s.is_finite() && *s > 0.0)
                }
                _ => {}
            }
        }
        r
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// `errors` error lines within `minutes`.
    Surge {
        errors: u64,
        minutes: u32,
    },
    NewPattern {
        template: String,
    },
    /// A request that took `secs`.
    Slow {
        secs: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub kind: Kind,
    /// The line that gave it.
    pub offset: u64,
    pub text: String,
}

/// What a tab's smart alerts remember between looks.
pub struct Watcher {
    pub rules: Rules,
    /// The log's format, once looked for: requests with their times.
    format: Option<Option<Format>>,
    /// Times (ms) of the recent error lines.
    times: VecDeque<i64>,
    /// A surge can signal (it has not, or the errors fell to half the limit since).
    armed: bool,
    known: HashSet<u64>,
    /// The part of the log to learn the known patterns from, before the first look.
    learn: Option<(u64, u64)>,
}

fn hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

impl Watcher {
    /// Rules for the lines from `start` (a line start) on: the patterns of the part before it
    /// are known.
    pub fn new(rules: Rules, start: u64) -> Watcher {
        Watcher {
            rules,
            format: None,
            times: VecDeque::new(),
            armed: true,
            known: HashSet::new(),
            learn: Some((start.saturating_sub(LEARN_BYTES), start)),
        }
    }

    /// Whether the log has request times, once its first look said (`None` before).
    pub fn has_durations(&self) -> Option<bool> {
        self.format
            .as_ref()
            .map(|f| f.as_ref().is_some_and(Format::has_durations))
    }

    fn learn_patterns(
        &mut self,
        buf: &TextBuf,
        from: u64,
        to: u64,
        cancel: &CancelToken,
    ) -> io::Result<bool> {
        // From a line start.
        let from = if from == 0 {
            0
        } else {
            filter::line_end_at(buf, from).map_or(to, |e| (e + 1).min(to))
        };
        let mut r = LineReader::at(buf, from);
        let mut n = 0u32;
        while let Some((off, l)) = r.next()? {
            if off >= to || self.known.len() >= KNOWN_MAX {
                break;
            }
            let (t, _) = patterns::template(&l[..l.len().min(LINE_MAX)]);
            self.known.insert(hash(&t));
            n += 1;
            if n.is_multiple_of(4096) && cancel.is_cancelled() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Looks at the complete lines from `from` (a line start) on; `now` (ms) is the time of the
    /// lines that have none. Returns where the next look starts and the signals, `None` when
    /// cancelled or the file could not be read.
    pub fn scan(
        &mut self,
        buf: &TextBuf,
        from: u64,
        now: i64,
        cancel: &CancelToken,
    ) -> Option<(u64, Vec<Signal>)> {
        if self.format.is_none() {
            self.format = Some(
                logformat::detect(buf)
                    .ok()
                    .flatten()
                    .filter(Format::has_requests),
            );
        }
        if let Some((a, b)) = self.learn.take() {
            if self.rules.new_patterns.is_some() && !self.learn_patterns(buf, a, b, cancel).ok()? {
                return None;
            }
        }
        let to = filter::line_start_at(buf, buf.len())?;
        let mut out = Vec::new();
        if to <= from {
            return Some((from, out));
        }
        let Watcher {
            rules,
            format,
            times,
            armed,
            known,
            ..
        } = self;
        let rules = *rules;
        let mut sp = format.as_ref().and_then(|f| f.as_ref()).map(Splitter::new);
        let mut r = LineReader::at(buf, from);
        let mut n = 0u32;
        let text = |l: &[u8]| String::from_utf8_lossy(&l[..l.len().min(LINE_MAX)]).into_owned();
        while let Some((off, l)) = r.next().ok()? {
            if off >= to {
                break;
            }
            n += 1;
            if n.is_multiple_of(4096) && cancel.is_cancelled() {
                return None;
            }
            let cut = &l[..l.len().min(LINE_MAX)];
            let (status, secs) = match sp.as_mut() {
                Some(sp) => {
                    if sp.split(l) == Split::Row {
                        sp.request(l)
                    } else {
                        (0, None)
                    }
                }
                None => (0, None),
            };
            let need_template = rules.new_patterns.is_some() || rules.surge.is_some();
            let (template, level) = if need_template {
                patterns::template(cut)
            } else {
                (String::new(), None)
            };
            if let Some((limit, minutes)) = rules.surge {
                let t = crate::timestamp::parse_bytes(cut)
                    .filter(|s| s.has_date)
                    .map_or(now, |s| s.utc_ms());
                let window = minutes as i64 * 60_000;
                while times.front().is_some_and(|&f| f <= t - window) {
                    times.pop_front();
                }
                if level == Some(Level::Error) || status >= 500 {
                    if times.len() == TIMES_MAX {
                        times.pop_front();
                    }
                    times.push_back(t);
                    if *armed && times.len() as u64 > limit as u64 {
                        *armed = false;
                        out.push(Signal {
                            kind: Kind::Surge {
                                errors: times.len() as u64,
                                minutes,
                            },
                            offset: off,
                            text: text(l),
                        });
                    }
                }
                if !*armed && times.len() as u64 <= limit as u64 / 2 {
                    *armed = true;
                }
            }
            if let Some(serious) = rules.new_patterns {
                let counts = !serious || matches!(level, Some(Level::Error | Level::Warn));
                if counts && known.len() < KNOWN_MAX && known.insert(hash(&template)) {
                    out.push(Signal {
                        kind: Kind::NewPattern { template },
                        offset: off,
                        text: text(l),
                    });
                }
            }
            if let (Some(limit), Some(s)) = (rules.slow, secs) {
                if s >= limit {
                    out.push(Signal {
                        kind: Kind::Slow { secs: s },
                        offset: off,
                        text: text(l),
                    });
                }
            }
        }
        Some((to, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding;
    use crate::file::{OpenMode, Source};
    use crate::index::LineIndex;
    use std::sync::Arc;

    fn buf(text: &str) -> (tempfile::TempDir, TextBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        std::fs::write(&path, text).unwrap();
        let src = Arc::new(Source::open(&path, OpenMode::Auto).unwrap());
        let det = encoding::detect(&src.read(0..src.len()).unwrap(), true);
        let len = src.len();
        (dir, TextBuf::new(src, LineIndex::new(len), det.codec))
    }

    /// The signals of a log whose first `before` lines were there when the alerts started.
    fn signals(lines: &[String], before: usize, rules: Rules) -> Vec<Kind> {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let start: usize = lines[..before].iter().map(|l| l.len() + 1).sum();
        let (_d, b) = buf(&text);
        let mut w = Watcher::new(rules, start as u64);
        let (next, s) = w.scan(&b, start as u64, 0, &CancelToken::new()).unwrap();
        assert_eq!(next, b.len());
        s.into_iter().map(|s| s.kind).collect()
    }

    fn at(sec: u32) -> String {
        format!(
            "2026-12-07 {:02}:{:02}:{:02}",
            10 + sec / 3600,
            sec / 60 % 60,
            sec % 60
        )
    }

    #[test]
    fn a_steady_error_rate_under_the_limit_never_signals() {
        // 4 errors a minute for five hours, against "more than 20 in 5 minutes".
        let lines: Vec<String> = (0..5 * 3600)
            .step_by(15)
            .map(|s| format!("{} ERROR db timeout after {} ms", at(s), s % 900))
            .collect();
        let rules = Rules {
            surge: Some((20, 5)),
            ..Default::default()
        };
        assert_eq!(signals(&lines, 0, rules), []);
    }

    #[test]
    fn a_surge_signals_once_and_again_after_it_calms_down() {
        let mut lines = Vec::new();
        let burst = |from: u32, lines: &mut Vec<String>| {
            for s in from..from + 30 {
                lines.push(format!("{} ERROR payment failed id={s}", at(s)));
            }
        };
        burst(0, &mut lines);
        // Quiet for ten minutes: INFO lines only.
        for s in (30..630).step_by(10) {
            lines.push(format!("{} INFO ok", at(s)));
        }
        burst(700, &mut lines);
        let rules = Rules {
            surge: Some((20, 5)),
            ..Default::default()
        };
        assert_eq!(
            signals(&lines, 0, rules),
            [
                Kind::Surge {
                    errors: 21,
                    minutes: 5
                },
                Kind::Surge {
                    errors: 21,
                    minutes: 5
                }
            ]
        );
    }

    #[test]
    fn web_server_errors_count_as_errors() {
        let lines: Vec<String> = (0..12)
            .map(|i| {
                format!(
                    "10.0.0.1 - - [07/Dec/2026:10:00:{i:02} +0000] \"GET /pay HTTP/1.1\" 502 12 \"-\" \"curl\""
                )
            })
            .collect();
        let rules = Rules {
            surge: Some((10, 1)),
            ..Default::default()
        };
        assert_eq!(
            signals(&lines, 0, rules),
            [Kind::Surge {
                errors: 11,
                minutes: 1
            }]
        );
    }

    #[test]
    fn a_new_pattern_against_the_log_before() {
        let mut lines: Vec<String> = (0..200)
            .map(|i| format!("{} WARN cache miss key=user{i}", at(i)))
            .collect();
        lines.push(format!("{} WARN cache miss key=user999", at(300)));
        lines.push(format!("{} ERROR disk full on /var", at(301)));
        lines.push(format!("{} ERROR disk full on /var", at(302)));
        lines.push(format!("{} INFO a brand new info line", at(303)));
        let serious = Rules {
            new_patterns: Some(true),
            ..Default::default()
        };
        assert_eq!(
            signals(&lines, 200, serious),
            [Kind::NewPattern {
                template: "ERROR disk full on /var".into()
            }]
        );
        let all = Rules {
            new_patterns: Some(false),
            ..Default::default()
        };
        assert_eq!(signals(&lines, 200, all).len(), 2);
    }

    #[test]
    fn slow_requests() {
        // nginx with $request_time last.
        let line = |i: u32, t: &str| {
            format!(
                "10.0.0.1 - - [07/Dec/2026:10:00:{i:02} +0000] \"GET /a HTTP/1.1\" 200 5 \"-\" \"curl\" {t}"
            )
        };
        let lines = [
            line(0, "0.120"),
            line(1, "2.500"),
            line(2, "0.300"),
            line(3, "7.000"),
        ];
        let rules = Rules {
            slow: Some(2.0),
            ..Default::default()
        };
        let (_d, b) = buf(&lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        let mut w = Watcher::new(rules, 0);
        let (_, s) = w.scan(&b, 0, 0, &CancelToken::new()).unwrap();
        assert_eq!(w.has_durations(), Some(true));
        assert_eq!(
            s.iter().map(|s| s.kind.clone()).collect::<Vec<_>>(),
            [Kind::Slow { secs: 2.5 }, Kind::Slow { secs: 7.0 }]
        );
        assert!(s[1].text.contains("7.000"));
    }

    /// False signals on a day of an ordinary log: errors at random, one a minute on average,
    /// from messages the log already had, against "more than 20 in 5 minutes" and new patterns.
    #[test]
    fn a_day_of_random_noise_gives_no_false_signals() {
        let mut seed = 12345u64;
        let mut rnd = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let messages = [
            "ERROR db timeout after {} ms",
            "ERROR payment {} declined code={}",
            "WARN cache miss key=user{}",
            "WARN slow query took {} ms on orders",
            "INFO request {} served in {} ms",
            "INFO user {} logged in from 10.0.{}.7",
        ];
        let mut lines = Vec::new();
        let mut before = 0;
        for sec in (0..86_400u32).step_by(10) {
            if sec == 43_200 {
                before = lines.len();
            }
            let k = if rnd(6) == 0 {
                rnd(2) as usize
            } else {
                2 + rnd(4) as usize
            };
            let mut text = messages[k].to_string();
            while let Some(i) = text.find("{}") {
                text.replace_range(i..i + 2, &rnd(100_000).to_string());
            }
            lines.push(format!(
                "2026-12-07 {:02}:{:02}:{:02} {text}",
                sec / 3600,
                sec / 60 % 60,
                sec % 60
            ));
        }
        let rules = Rules {
            surge: Some((20, 5)),
            new_patterns: Some(false),
            slow: None,
        };
        assert_eq!(signals(&lines, before, rules), []);
    }

    #[test]
    fn rules_as_a_line() {
        let r = Rules {
            surge: Some((20, 5)),
            new_patterns: Some(true),
            slow: Some(2.5),
        };
        assert_eq!(r.line(), "surge=20/5;new=1;slow=2.5");
        assert_eq!(Rules::parse(&r.line()), r);
        assert_eq!(Rules::parse(""), Rules::default());
        assert_eq!(Rules::parse("surge=0/5;slow=-1;x=1"), Rules::default());
    }
}
