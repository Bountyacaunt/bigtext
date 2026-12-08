//! Messages with `{name}` placeholders: filled in, and put into another language after the
//! fact (a library message reaches the interface as text; its values are found again by the
//! template it was made from, and the translated template is filled with them).

/// `text` with its `{name}` placeholders filled in.
pub fn fill(text: &str, args: &[(&str, &str)]) -> String {
    let mut out = text.to_string();
    for (k, v) in args {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// `msg` (one or more sentences of `texts`) in another language: each sentence that is one of
/// them goes through `tr`, its values kept; anything else stays as it is.
pub fn localize(
    msg: &str,
    texts: &[&'static str],
    tr: &dyn Fn(&'static str) -> &'static str,
) -> String {
    let mut out = String::new();
    let mut rest = msg;
    'next: while !rest.is_empty() {
        for t in texts.iter().filter(|t| !t.is_empty()) {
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
pub(crate) fn match_text<'a>(
    text: &'a str,
    s: &'a str,
) -> Option<(Vec<(&'a str, &'a str)>, usize)> {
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
