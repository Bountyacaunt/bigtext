//! Private S3 objects, also in S3-compatible stores (MinIO, Ceph, R2): AWS keys from the
//! environment or the shared files (`~/.aws/credentials`, `~/.aws/config`, a profile), and
//! Signature Version 4 on every request, so `s3://bucket/key` is read in parts like a web file
//! (see [`crate::remote::HttpRange::open_s3`]).
//!
//! The keys stay in memory: they are never written to a file or a log, and messages name where
//! they came from, never the keys themselves.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// The SHA-256 of an empty body: what a GET sends.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// The region tried when none is set; S3 names the bucket's own region if it is another.
pub const DEFAULT_REGION: &str = "us-east-1";

/// The messages about S3, with `{name}` placeholders: [`fill`] makes a message of one, and an
/// interface puts a message into its own language with [`localize`].
pub mod texts {
    pub const NO_OBJECT: &str = "There is no object {obj} (NoSuchKey).";
    pub const NO_BUCKET: &str = "There is no bucket {bucket} (NoSuchBucket).";
    pub const BAD_SIGNATURE: &str = "S3 did not accept the signature (SignatureDoesNotMatch): the secret key from {from} does not belong to its access key.";
    pub const UNKNOWN_KEY: &str =
        "S3 does not know the access key from {from} (InvalidAccessKeyId).";
    pub const EXPIRED: &str = "The session token from {from} has expired ({code}).";
    pub const REFUSED: &str =
        "S3 refused to read {obj} ({code}): the keys from {from} are not allowed to.";
    pub const STATUS_CODE_MESSAGE: &str = "S3 answered with HTTP status {status}: {code} ({msg}).";
    pub const STATUS_CODE: &str = "S3 answered with HTTP status {status}: {code}.";
    pub const STATUS: &str = "S3 answered with HTTP status {status}.";
    pub const HTTP_STATUS: &str = "The server answered with HTTP status {code}.";
    pub const NO_LENGTH: &str = "S3 sent a part without the object's length.";
    pub const WHOLE: &str = "The server sent the whole object instead of a part.";
    pub const REGIONS: &str = "S3 kept naming another region for the bucket.";
    pub const NOT_ENDPOINT: &str = "Not an endpoint address: {endpoint}.";
    pub const NO_KEYS: &str = "The object is not public, and no AWS keys were found: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or put them in ~/.aws/credentials (AWS_PROFILE picks the profile).";
    pub const SSO: &str = "The profile {profile} signs in with AWS SSO; BigText reads keys only from the environment and the credentials files.";
    pub const PROCESS: &str = "The profile {profile} gets its keys from a program; BigText reads keys only from the environment and the credentials files.";
    pub const ROLE: &str = "The profile {profile} takes on a role; BigText reads keys only from the environment and the credentials files.";

    /// All of them, the more specific of two that start alike first.
    pub const ALL: [&str; 19] = [
        NO_OBJECT,
        NO_BUCKET,
        BAD_SIGNATURE,
        UNKNOWN_KEY,
        EXPIRED,
        REFUSED,
        STATUS_CODE_MESSAGE,
        STATUS_CODE,
        STATUS,
        HTTP_STATUS,
        NO_LENGTH,
        WHOLE,
        REGIONS,
        NOT_ENDPOINT,
        NO_KEYS,
        SSO,
        PROCESS,
        ROLE,
        // Kept last: a message that is not one of these is left as it is.
        "",
    ];
}

/// `text` with its `{name}` placeholders filled in.
pub fn fill(text: &str, args: &[(&str, &str)]) -> String {
    let mut out = text.to_string();
    for (k, v) in args {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// `msg` (one or more sentences of [`texts`]) in another language: each sentence that is one
/// of them goes through `tr`, its values kept; anything else stays as it is.
pub fn localize(msg: &str, tr: &dyn Fn(&'static str) -> &'static str) -> String {
    let mut out = String::new();
    let mut rest = msg;
    'next: while !rest.is_empty() {
        for t in texts::ALL.iter().filter(|t| !t.is_empty()) {
            if let Some((args, used)) = match_text(t, rest) {
                out.push_str(&fill(tr(t), &args));
                rest = &rest[used..];
                let trimmed = rest.trim_start();
                out.push_str(&rest[..rest.len() - trimmed.len()]);
                rest = trimmed;
                continue 'next;
            }
        }
        out.push_str(rest);
        break;
    }
    out
}

/// How `text` matches the start of `s`: the values of its placeholders and the bytes it covers.
/// A sentence ends at the end of `s` or before a space; `{code}` and `{status}` are letters
/// and digits (an object's name can hold " (").
fn match_text<'a>(text: &'a str, s: &'a str) -> Option<(Vec<(&'a str, &'a str)>, usize)> {
    let (mut lits, mut names, mut r) = (Vec::new(), Vec::new(), text);
    while let Some(a) = r.find('{') {
        let b = a + r[a..].find('}')?;
        lits.push(&r[..a]);
        names.push(&r[a + 1..b]);
        r = &r[b + 1..];
    }
    lits.push(r);
    if !s.starts_with(lits[0]) {
        return None;
    }
    let mut args = Vec::new();
    let used = match_rest(&lits, &names, s, lits[0].len(), &mut args)?;
    Some((args, used))
}

/// Matches placeholder `args.len()` and what follows it from byte `at` on, trying each place
/// the next literal occurs.
fn match_rest<'a>(
    lits: &[&'a str],
    names: &[&'a str],
    s: &'a str,
    at: usize,
    args: &mut Vec<(&'a str, &'a str)>,
) -> Option<usize> {
    let i = args.len();
    if i == names.len() {
        let ends = s[at..].is_empty() || s[at..].starts_with(char::is_whitespace);
        return ends.then_some(at);
    }
    let lit = lits[i + 1];
    let ends: Vec<usize> = if lit.is_empty() {
        vec![s.len()]
    } else {
        s[at..].match_indices(lit).map(|(k, _)| at + k).collect()
    };
    for end in ends {
        let v = &s[at..end];
        let word = matches!(names[i], "code" | "status");
        if v.is_empty() || word && !v.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        args.push((names[i], v));
        if let Some(used) = match_rest(lits, names, s, end + lit.len(), args) {
            return Some(used);
        }
        args.pop();
    }
    None
}

/// AWS keys and where they came from.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key: String,
    secret_key: String,
    pub session_token: Option<String>,
    /// For messages: "AWS_ACCESS_KEY_ID", "profile prod in C:\Users\me\.aws\credentials".
    pub from: String,
}

impl Credentials {
    pub fn new(
        access_key: &str,
        secret_key: &str,
        session_token: Option<&str>,
        from: &str,
    ) -> Self {
        Credentials {
            access_key: access_key.trim().to_string(),
            secret_key: secret_key.trim().to_string(),
            session_token: session_token
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string),
            from: from.to_string(),
        }
    }
}

/// The secret key and the session token are never shown.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key", &self.access_key)
            .field("secret_key", &"<hidden>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<hidden>"),
            )
            .field("from", &self.from)
            .finish()
    }
}

/// What the environment and the shared files say about S3.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub creds: Option<Credentials>,
    pub region: Option<String>,
    /// An S3-compatible endpoint (`AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL`, `endpoint_url`):
    /// objects are addressed by path there (`http://minio:9000/bucket/key`).
    pub endpoint: Option<String>,
    pub profile: String,
    /// Why the profile has no keys BigText can use: a sentence naming where they would come
    /// from ([`texts::SSO`], [`texts::PROCESS`], [`texts::ROLE`]).
    pub unsupported: Option<String>,
}

static OVERRIDE: Mutex<Option<Config>> = Mutex::new(None);

/// Uses `c` instead of the environment and the files (the self-test's S3 server), or the
/// environment again with `None`.
pub fn set_config_for_test(c: Option<Config>) {
    *OVERRIDE.lock().unwrap() = c;
}

/// The S3 settings of this computer, read again each time (keys can change between opens).
pub fn config() -> Config {
    if let Some(c) = OVERRIDE.lock().unwrap().clone() {
        return c;
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    config_from(&|k| std::env::var(k).ok(), home.as_deref())
}

/// The settings from these environment variables and files: the keys from
/// `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`), else from the
/// profile (`AWS_PROFILE`, else `default`) in the credentials file, else in the config file;
/// the region from `AWS_REGION`, `AWS_DEFAULT_REGION` or the profile.
pub fn config_from(env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Config {
    let var = |k: &str| {
        env(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let profile = var("AWS_PROFILE")
        .or_else(|| var("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".into());
    let file = |var_name: &str, name: &str| {
        var(var_name)
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".aws").join(name)))
    };
    let cred_path = file("AWS_SHARED_CREDENTIALS_FILE", "credentials");
    let conf_path = file("AWS_CONFIG_FILE", "config");
    let read = |p: &Option<PathBuf>| {
        p.as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| ini(&t))
            .unwrap_or_default()
    };
    let (cred_file, conf_file) = (read(&cred_path), read(&conf_path));
    let in_creds = cred_file.get(&profile);
    let in_conf = conf_file.get(&format!("profile {profile}")).or_else(|| {
        (profile == "default")
            .then(|| conf_file.get("default"))
            .flatten()
    });
    let mut c = Config {
        profile: profile.clone(),
        ..Default::default()
    };
    let keys_of = |s: Option<&HashMap<String, String>>, from: &Option<PathBuf>| {
        let s = s?;
        let (ak, sk) = (s.get("aws_access_key_id")?, s.get("aws_secret_access_key")?);
        let place = from
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        Some(Credentials::new(
            ak,
            sk,
            s.get("aws_session_token").map(String::as_str),
            &format!("profile {profile} in {place}"),
        ))
    };
    c.creds = match (var("AWS_ACCESS_KEY_ID"), var("AWS_SECRET_ACCESS_KEY")) {
        (Some(ak), Some(sk)) => Some(Credentials::new(
            &ak,
            &sk,
            var("AWS_SESSION_TOKEN").as_deref(),
            "AWS_ACCESS_KEY_ID",
        )),
        _ => keys_of(in_creds, &cred_path).or_else(|| keys_of(in_conf, &conf_path)),
    };
    if c.creds.is_none() {
        // Keys a profile would get elsewhere.
        let has = |k: &str| {
            in_creds.is_some_and(|s| s.contains_key(k))
                || in_conf.is_some_and(|s| s.contains_key(k))
        };
        let why = if has("sso_session") || has("sso_start_url") {
            Some(texts::SSO)
        } else if has("credential_process") {
            Some(texts::PROCESS)
        } else if has("role_arn") {
            Some(texts::ROLE)
        } else {
            None
        };
        c.unsupported = why.map(|t| fill(t, &[("profile", &profile)]));
    }
    c.region = var("AWS_REGION")
        .or_else(|| var("AWS_DEFAULT_REGION"))
        .or_else(|| in_conf.and_then(|s| s.get("region")).cloned());
    c.endpoint = var("AWS_ENDPOINT_URL_S3")
        .or_else(|| var("AWS_ENDPOINT_URL"))
        .or_else(|| in_conf.and_then(|s| s.get("endpoint_url")).cloned())
        .map(|e| e.trim_end_matches('/').to_string());
    c
}

/// An INI file's sections and their keys (`#` and `;` start comments).
fn ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut section: Option<String> = None;
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
            out.entry(name.clone()).or_default();
            section = Some(name);
            continue;
        }
        if let (Some(s), Some((k, v))) = (&section, l.split_once('=')) {
            out.entry(s.clone())
                .or_default()
                .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    out
}

/// Where an object is asked for: its URL, and the host and path that are signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub url: String,
    pub host: String,
    pub path: String,
}

/// The object's address: by path on a custom endpoint and for bucket names that cannot be a
/// host name (dots, capitals), else as `bucket.s3.region.amazonaws.com`.
pub fn target(cfg: &Config, bucket: &str, key: &str, region: &str) -> Result<Target, String> {
    let key = uri_encode(key, false);
    if let Some(e) = &cfg.endpoint {
        let (scheme, rest) = e
            .split_once("://")
            .ok_or_else(|| fill(texts::NOT_ENDPOINT, &[("endpoint", e)]))?;
        let (authority, base) = match rest.split_once('/') {
            Some((a, b)) => (a, format!("/{}", b.trim_matches('/'))),
            None => (rest, String::new()),
        };
        let host = match (scheme, authority.rsplit_once(':')) {
            ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h.to_string(),
            _ => authority.to_string(),
        };
        let base = if base == "/" { String::new() } else { base };
        let path = format!("{base}/{}/{key}", uri_encode(bucket, true));
        return Ok(Target {
            url: format!("{scheme}://{authority}{path}"),
            host,
            path,
        });
    }
    let dns = !bucket.is_empty()
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let (host, path) = if dns {
        (
            format!("{bucket}.s3.{region}.amazonaws.com"),
            format!("/{key}"),
        )
    } else {
        (
            format!("s3.{region}.amazonaws.com"),
            format!("/{}/{key}", uri_encode(bucket, true)),
        )
    };
    Ok(Target {
        url: format!("https://{host}{path}"),
        host,
        path,
    })
}

/// URI encoding as SigV4 wants it: unreserved characters stay, everything else is `%XX`; `/`
/// stays too unless `slash`.
pub fn uri_encode(s: &str, slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' if !slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The headers that sign a request without a body for S3: `x-amz-date`,
/// `x-amz-content-sha256`, `x-amz-security-token` (with a session token) and `authorization`.
/// `extra` are other headers to sign, as `(lowercase name, value)` (the range).
pub fn sign(
    creds: &Credentials,
    region: &str,
    method: &str,
    t: &Target,
    extra: &[(&str, &str)],
    now: SystemTime,
) -> Vec<(String, String)> {
    let amz_date = amz_date(now);
    let date = &amz_date[..8];
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), t.host.clone()),
        ("x-amz-content-sha256".into(), EMPTY_SHA256.into()),
        ("x-amz-date".into(), amz_date.clone()),
    ];
    if let Some(tok) = &creds.session_token {
        headers.push(("x-amz-security-token".into(), tok.clone()));
    }
    for (k, v) in extra {
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    headers.sort();
    let signed: Vec<&str> = headers.iter().map(|h| h.0.as_str()).collect();
    let signed = signed.join(";");
    let canonical = canonical_request(method, &t.path, "", &headers, &signed, EMPTY_SHA256);
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let key = signing_key(&creds.secret_key, date, region, "s3");
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    let mut out: Vec<(String, String)> = headers
        .into_iter()
        .filter(|h| h.0.starts_with("x-amz-"))
        .collect();
    out.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            creds.access_key
        ),
    ));
    out
}

/// The canonical request of SigV4 (headers sorted, lowercase names, trimmed values).
fn canonical_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    signed: &str,
    payload: &str,
) -> String {
    let mut s = format!("{method}\n{path}\n{query}\n");
    for (k, v) in headers {
        s.push_str(&format!("{k}:{v}\n"));
    }
    s.push_str(&format!("\n{signed}\n{payload}"));
    s
}

/// The key that signs requests of one day, region and service.
fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, service.as_bytes());
    hmac(&k, b"aws4_request")
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |x: u8| k.map(|b| b ^ x);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `20130524T000000Z`.
fn amz_date(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let days = secs.div_euclid(86_400) + crate::timestamp::days_from_civil(1970, 1, 1);
    let (y, m, d) = crate::timestamp::civil_from_days(days);
    let s = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// `20130524T000000Z` back to a time (the self-test's S3 server checks signatures with it).
pub fn parse_amz_date(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let days = crate::timestamp::days_from_civil(n(0..4)?, n(4..6)?, n(6..8)?)
        - crate::timestamp::days_from_civil(1970, 1, 1);
    let secs = days * 86_400 + n(9..11)? * 3600 + n(11..13)? * 60 + n(13..15)?;
    u64::try_from(secs)
        .ok()
        .map(|x| UNIX_EPOCH + std::time::Duration::from_secs(x))
}

/// S3's error document: its `<Code>` and `<Message>`.
pub fn error_of(body: &str) -> Option<(String, String)> {
    let tag = |t: &str| {
        let a = body.find(&format!("<{t}>"))? + t.len() + 2;
        let b = body[a..].find(&format!("</{t}>"))? + a;
        Some(body[a..b].trim().to_string())
    };
    Some((tag("Code")?, tag("Message").unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn messages_are_put_into_another_language_sentence_by_sentence() {
        // A stand-in translation: the texts upside down, placeholders kept.
        let tr = |t: &'static str| -> &'static str {
            match t {
                texts::HTTP_STATUS => "HTTP {code} (server)",
                texts::NO_KEYS => "no keys",
                texts::SSO => "profile {profile}: SSO",
                texts::STATUS_CODE => "{code} / {status}",
                texts::STATUS => "status {status}",
                texts::REFUSED => "{from} may not read {obj} [{code}]",
                _ => t,
            }
        };
        let msg = format!(
            "{} {} {}",
            fill(texts::HTTP_STATUS, &[("code", "403")]),
            texts::NO_KEYS,
            fill(texts::SSO, &[("profile", "dev")])
        );
        assert_eq!(
            localize(&msg, &tr),
            "HTTP 403 (server) no keys profile dev: SSO"
        );
        // Of two texts that start alike, the one that fits.
        let m = fill(
            texts::STATUS_CODE,
            &[("status", "500"), ("code", "SlowDown")],
        );
        assert_eq!(localize(&m, &tr), "SlowDown / 500");
        assert_eq!(
            localize("S3 answered with HTTP status 500.", &tr),
            "status 500"
        );
        let m = fill(
            texts::REFUSED,
            &[
                ("obj", "s3://b/k (1).log"),
                ("code", "AccessDenied"),
                ("from", "profile x in C:\\a b\\credentials"),
            ],
        );
        assert_eq!(
            localize(&m, &tr),
            "profile x in C:\\a b\\credentials may not read s3://b/k (1).log [AccessDenied]"
        );
        // Anything else stays as it is.
        assert_eq!(localize("connection refused", &tr), "connection refused");
        assert_eq!(
            localize("S3 answered with HTTP status 503. And then", &tr),
            "status 503 And then"
        );
        let m = fill(texts::NOT_ENDPOINT, &[("endpoint", "minio.local:9000")]);
        assert_eq!(localize(&m, &|t| t), m);
        assert_eq!(
            match_text(texts::NOT_ENDPOINT, &m).unwrap().0,
            [("endpoint", "minio.local:9000")]
        );
        for t in texts::ALL.iter().filter(|t| !t.is_empty()) {
            assert!(t.ends_with('.'), "{t}");
        }
    }

    fn at(amz: &str) -> SystemTime {
        // "20130524T000000Z"
        let n = |r: std::ops::Range<usize>| amz[r].parse::<i64>().unwrap();
        let days = crate::timestamp::days_from_civil(n(0..4), n(4..6), n(6..8))
            - crate::timestamp::days_from_civil(1970, 1, 1);
        let secs = days * 86_400 + n(9..11) * 3600 + n(11..13) * 60 + n(13..15);
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    }

    #[test]
    fn hmac_and_the_signing_key_match_the_published_vectors() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231, test case 6: a key longer than the block.
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // AWS: "Examples of how to derive a signing key for Signature Version 4".
        assert_eq!(
            hex(&signing_key(
                "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                "20120215",
                "us-east-1",
                "iam"
            )),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
        assert_eq!(amz_date(at("20130524T000000Z")), "20130524T000000Z");
        assert_eq!(amz_date(at("20261208T235959Z")), "20261208T235959Z");
        assert_eq!(
            parse_amz_date("20261208T235959Z"),
            Some(at("20261208T235959Z"))
        );
        assert_eq!(parse_amz_date("2026-12-08"), None);
    }

    #[test]
    fn a_get_object_request_is_signed_as_aws_documents_it() {
        // AWS S3 documentation, "Signature Calculations for the Authorization Header:
        // Transferring Payload in a Single Chunk", GET Object.
        let creds = Credentials::new(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            None,
            "test",
        );
        let t = Target {
            url: "https://examplebucket.s3.amazonaws.com/test.txt".into(),
            host: "examplebucket.s3.amazonaws.com".into(),
            path: "/test.txt".into(),
        };
        let h = sign(
            &creds,
            "us-east-1",
            "GET",
            &t,
            &[("range", "bytes=0-9")],
            at("20130524T000000Z"),
        );
        let get = |k: &str| h.iter().find(|x| x.0 == k).map(|x| x.1.as_str());
        assert_eq!(get("x-amz-date"), Some("20130524T000000Z"));
        assert_eq!(get("x-amz-content-sha256"), Some(EMPTY_SHA256));
        assert_eq!(
            get("authorization"),
            Some(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
                 Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            )
        );
        // A session token is signed and sent.
        let tok = Credentials::new("AK", "SK", Some("TOKEN"), "test");
        let h = sign(&tok, "eu-west-1", "GET", &t, &[], at("20130524T000000Z"));
        assert!(h
            .iter()
            .any(|x| x.0 == "x-amz-security-token" && x.1 == "TOKEN"));
        assert!(h.iter().any(|x| x.0 == "authorization"
            && x.1.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            )));
    }

    #[test]
    fn keys_come_from_the_environment_then_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let aws = dir.path().join(".aws");
        std::fs::create_dir_all(&aws).unwrap();
        std::fs::write(
            aws.join("credentials"),
            "# keys\n[default]\naws_access_key_id = AKDEFAULT\naws_secret_access_key = SKDEFAULT\n\n\
             [prod]\naws_access_key_id=AKPROD\naws_secret_access_key=SKPROD\naws_session_token=TPROD\n",
        )
        .unwrap();
        std::fs::write(
            aws.join("config"),
            "[default]\nregion = eu-central-1\n[profile prod]\nregion=ap-south-1\n\
             [profile minio]\naws_access_key_id=AKMINIO\naws_secret_access_key=SKMINIO\nendpoint_url = http://127.0.0.1:9000/\n\
             [profile sso]\nsso_session = corp\n[profile role]\nrole_arn = arn:aws:iam::1:role/x\nsource_profile = default\n",
        )
        .unwrap();
        let cfg = |vars: &[(&str, &str)]| {
            let vars: HashMap<String, String> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            config_from(&|k| vars.get(k).cloned(), Some(dir.path()))
        };
        let c = cfg(&[]);
        let k = c.creds.clone().unwrap();
        assert_eq!(
            (k.access_key.as_str(), k.secret_key.as_str()),
            ("AKDEFAULT", "SKDEFAULT")
        );
        assert!(k.from.starts_with("profile default in "), "{}", k.from);
        assert_eq!(c.region.as_deref(), Some("eu-central-1"));
        let c = cfg(&[("AWS_PROFILE", "prod")]);
        let k = c.creds.unwrap();
        assert_eq!(
            (k.access_key.as_str(), k.session_token.as_deref()),
            ("AKPROD", Some("TPROD"))
        );
        assert_eq!(c.region.as_deref(), Some("ap-south-1"));
        // The environment comes first, for the keys and the region.
        let c = cfg(&[
            ("AWS_ACCESS_KEY_ID", "AKENV"),
            ("AWS_SECRET_ACCESS_KEY", "SKENV"),
            ("AWS_REGION", "us-west-2"),
            ("AWS_PROFILE", "prod"),
        ]);
        assert_eq!(c.creds.as_ref().unwrap().access_key, "AKENV");
        assert_eq!(c.creds.as_ref().unwrap().from, "AWS_ACCESS_KEY_ID");
        assert_eq!(c.region.as_deref(), Some("us-west-2"));
        // Keys in the config file and an endpoint of its own.
        let c = cfg(&[("AWS_PROFILE", "minio")]);
        assert_eq!(c.creds.as_ref().unwrap().access_key, "AKMINIO");
        assert_eq!(c.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        // Profiles whose keys come from elsewhere say so.
        let c = cfg(&[("AWS_PROFILE", "sso")]);
        assert!(c.creds.is_none());
        assert_eq!(
            c.unsupported.as_deref(),
            Some("The profile sso signs in with AWS SSO; BigText reads keys only from the environment and the credentials files.")
        );
        let c = cfg(&[("AWS_PROFILE", "role")]);
        assert!(c
            .unsupported
            .is_some_and(|u| u.starts_with("The profile role takes on a role;")));
        let c = cfg(&[("AWS_PROFILE", "nothing")]);
        assert!(c.creds.is_none() && c.unsupported.is_none());
        // No home folder, no files.
        assert_eq!(config_from(&|_| None, None).creds, None);
        // The secret never shows in Debug.
        let shown = format!("{:?}", cfg(&[]));
        assert!(
            !shown.contains("SKDEFAULT") && shown.contains("<hidden>"),
            "{shown}"
        );
    }

    #[test]
    fn objects_are_addressed_by_host_or_by_path() {
        let aws = Config::default();
        assert_eq!(
            target(&aws, "logs", "2026/12/app log+1.gz", "eu-west-1").unwrap(),
            Target {
                url: "https://logs.s3.eu-west-1.amazonaws.com/2026/12/app%20log%2B1.gz".into(),
                host: "logs.s3.eu-west-1.amazonaws.com".into(),
                path: "/2026/12/app%20log%2B1.gz".into(),
            }
        );
        // A dot in the name would break the certificate's host name.
        assert_eq!(
            target(&aws, "my.logs", "a.log", "us-east-1").unwrap().url,
            "https://s3.us-east-1.amazonaws.com/my.logs/a.log"
        );
        let minio = Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            ..Default::default()
        };
        let t = target(&minio, "logs", "a/b.log", "us-east-1").unwrap();
        assert_eq!(
            (t.url.as_str(), t.host.as_str(), t.path.as_str()),
            (
                "http://127.0.0.1:9000/logs/a/b.log",
                "127.0.0.1:9000",
                "/logs/a/b.log"
            )
        );
        let https = Config {
            endpoint: Some("https://store.example.com:443/s3".into()),
            ..Default::default()
        };
        let t = target(&https, "logs", "x", "auto").unwrap();
        assert_eq!(
            (t.url.as_str(), t.host.as_str()),
            (
                "https://store.example.com:443/s3/logs/x",
                "store.example.com"
            )
        );
        let bad = Config {
            endpoint: Some("store.example.com".into()),
            ..Default::default()
        };
        assert!(target(&bad, "logs", "x", "auto").is_err());
        assert_eq!(uri_encode("a b/ç~", false), "a%20b/%C3%A7~");
        assert_eq!(uri_encode("a/b", true), "a%2Fb");
        assert_eq!(
            error_of("<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>"),
            Some(("AccessDenied".into(), "Access Denied".into()))
        );
        assert_eq!(error_of("<html>"), None);
    }
}
