//! A command line fit to print, store and send: what could be a secret is masked. It fails closed:
//! a masked harmless word costs little, a printed token doesn't come back.

const MASK: &str = "[redacted]";
const MAX_CHARS: usize = 200;

/// Parts of a flag's, variable's or header's name whose value is masked.
const SECRET_NAMES: &[&str] =
    &["pass", "pwd", "secret", "token", "key", "auth", "cred", "cookie", "session", "bearer", "signature", "dsn", "conn", "header"];
/// How well-known tokens begin.
const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_",
    "pk_",
    "rk_",
    "xox",
    "akia",
    "asia",
    "eyj",
    "aiza",
    "npm_",
    "pypi-",
];
/// Short flags that take a password, a user with a password, or a header.
const SECRET_FLAGS: &[&str] = &["-p", "-u", "-H", "-a", "-b"];
/// An unbroken run of letters and digits this long is taken for a token.
const TOKEN_LEN: usize = 24;

/// The arguments joined by spaces, at most 200 characters, with secrets masked: the value of a
/// flag or variable with a telling name, of `-p`, `-u`, `-H`, `-a` and `-b`, credentials and query
/// of a URL, anything like a token, and any argument with white space in it (a script or a
/// header) whole.
pub fn redact_argv(argv: &[String]) -> String {
    let mut out: Vec<String> = Vec::with_capacity(argv.len());
    let mut value_next = false;
    for (i, arg) in argv.iter().enumerate() {
        out.push(if value_next { MASK.to_string() } else { redact_arg(arg, i == 0) });
        value_next = arg.starts_with('-') && !arg.contains('=') && (SECRET_FLAGS.contains(&arg.as_str()) || telling(arg));
    }
    let line = out.join(" ");
    match line.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => format!("{}...", &line[..i]),
        None => line,
    }
}

/// [`redact_argv`] for a command line whose arguments are already joined. A secret with a space, a
/// script or a header is then no longer one argument, so everything after the first word that can
/// introduce one is masked: a telling name, a secret's short flag, a shell's `-c`, a header's colon.
pub fn redact_line(line: &str) -> String {
    let mut words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    let introduces = |w: &String| {
        let short = w.starts_with('-') && !w.starts_with("--");
        telling(w) || w.ends_with(':') || (short && (w.ends_with('c') || SECRET_FLAGS.iter().any(|f| w.starts_with(f))))
    };
    if let Some(i) = words.iter().skip(1).position(introduces).map(|i| i + 1)
        && i + 1 < words.len()
    {
        words.truncate(i + 1);
        words.push(MASK.to_string());
    }
    redact_argv(&words)
}

fn telling(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|s| n.contains(s))
}

fn redact_arg(arg: &str, program: bool) -> String {
    if program {
        // A path, which may have spaces; a program can also write its own title here.
        return if arg.contains('=') || arg.contains("://") || like_token(arg) { MASK.to_string() } else { arg.to_string() };
    }
    if arg.contains(char::is_whitespace) {
        return MASK.to_string();
    }
    if let Some(at) = SECRET_FLAGS.iter().find(|f| arg.len() > f.len() && arg.starts_with(**f)) {
        return format!("{at}{MASK}");
    }
    // A URL can have its own `=`; one before it is a flag's or a variable's.
    if let Some((name, value)) = arg.split_once('=').filter(|(name, _)| !name.contains("://")) {
        return if telling(name) || like_token(name) {
            format!("{}={MASK}", if like_token(name) { MASK } else { name })
        } else {
            format!("{name}={}", redact_value(value))
        };
    }
    redact_value(arg)
}

fn redact_value(v: &str) -> String {
    if let Some((scheme, rest)) = v.split_once("://") {
        return redact_url(scheme, rest);
    }
    // user:password@host, or name:value with a telling name.
    let named = v.split_once(':').is_some_and(|(name, _)| telling(name));
    if named || (v.contains(':') && v.contains('@')) || like_token(v) { MASK.to_string() } else { v.to_string() }
}

/// Only the scheme and host, and the path when it has nothing like a token.
fn redact_url(scheme: &str, rest: &str) -> String {
    let Some(rest) = rest.rsplit_once('@').map(|(_, host)| host).or(Some(rest)).filter(|_| !like_token(scheme)) else {
        return MASK.to_string();
    };
    let kept = &rest[..rest.find(['?', '#', ';']).unwrap_or(rest.len())];
    if like_token(kept) || kept.contains('=') { format!("{scheme}://{MASK}") } else { format!("{scheme}://{kept}") }
}

/// Whether any part of `v` looks like a token: it begins like one, or is a long run of letters and
/// digits with a digit in it.
fn like_token(v: &str) -> bool {
    let run = |c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+');
    v.split(run).any(|part| {
        let lower = part.to_ascii_lowercase();
        TOKEN_PREFIXES.iter().any(|p| lower.starts_with(p) && part.len() >= p.len() + 8)
            || part.split(['-', '_', '+']).any(|p| p.len() >= TOKEN_LEN && p.chars().any(|c| c.is_ascii_digit()))
    })
}
