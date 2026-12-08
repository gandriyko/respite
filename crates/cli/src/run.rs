//! `respite run`: execute requests, print human text or `respite.run/v1` JSON.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Args, ValueEnum};
use http_env::ResolveError;
use http_exec::{Context, Error, Exchange, SentRequest};
use http_syntax::Request;
use serde_json::{Map, Value, json};

use crate::{BOLD, CliError, DIM, EnvArgs, Format, GREEN, Loaded, RED, YELLOW, environment, find, load, paint, status_color};

const MASK: &str = "••••";
const SENSITIVE: [&str; 3] = ["authorization", "cookie", "x-api-key"];

#[derive(Args)]
pub(crate) struct RunArgs {
    /// .http file, or `-` for request block(s) on stdin (no file: History records an empty file)
    file: PathBuf,
    /// Names, `:LINE` or `#N`; none = every request in file order
    requests: Vec<String>,
    #[command(flatten)]
    env: EnvArgs,
    #[arg(long, value_enum)]
    pub output: Option<Format>,
    /// Parts to print [default: body for human, all for JSON]
    #[arg(long, value_enum, value_delimiter = ',')]
    include: Vec<Part>,
    /// Cap the printed body, e.g. 64KB
    #[arg(long, value_parser = parse_size)]
    max_body: Option<usize>,
    /// Print only the JSONPath matches of a JSON body, e.g. '$.items[*].id'
    #[arg(long)]
    jsonpath: Option<String>,
    /// Stop at the first failure
    #[arg(long)]
    fail_fast: bool,
    /// Show the resolved request without sending it
    #[arg(long)]
    dry_run: bool,
    /// Never ask: missing @prompt values and @note confirmations become errors
    #[arg(long)]
    non_interactive: bool,
    /// For an agent (`respite mcp`, a Claude Code shell): with no requests named, confirm that every
    /// request in the file may be sent, those that change data included. Pass it only after asking the user
    #[arg(long)]
    all: bool,
    /// Exit 1 when a response is 4xx/5xx
    #[arg(long)]
    fail_on_status: bool,
    /// Timeout of requests without `# @timeout`, e.g. 120s, 500ms, 2m (bare number = seconds);
    /// replaces `request.timeout_ms`; 0 = no limit
    #[arg(long, value_parser = parse_timeout)]
    timeout: Option<std::time::Duration>,
}

fn parse_timeout(s: &str) -> Result<std::time::Duration, String> {
    http_exec::parse_duration(s).ok_or_else(|| format!("invalid timeout '{s}' (e.g. 120s, 500ms, 2m)"))
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq)]
enum Part {
    Headers,
    Body,
    Timing,
}

pub(crate) fn parse_size(s: &str) -> Result<usize, String> {
    let u = s.trim().to_ascii_uppercase();
    let (num, mult) = [("MB", 1 << 20), ("KB", 1 << 10), ("B", 1)]
        .iter()
        .find_map(|(suf, m)| u.strip_suffix(suf).map(|n| (n.to_string(), *m)))
        .unwrap_or((u.clone(), 1));
    num.trim().parse::<usize>().map(|n| n * mult).map_err(|_| format!("invalid size '{s}'"))
}

enum Outcome {
    Done(Box<Exchange>),
    Dry(SentRequest),
}

pub(crate) fn run(args: RunArgs) -> Result<u8, CliError> {
    let loaded = if args.file.as_os_str() == "-" { load_stdin()? } else { load(&args.file)? };
    run_loaded(args, loaded)
}

pub(crate) fn run_loaded(args: RunArgs, loaded: Loaded) -> Result<u8, CliError> {
    let format = Format::resolve(args.output);
    let stdin = args.file.as_os_str() == "-";
    let indices: Vec<usize> = if args.requests.is_empty() {
        (0..loaded.file.requests.len()).collect()
    } else {
        args.requests.iter().map(|a| find(&loaded, a)).collect::<Result<_, _>>()?
    };
    if indices.is_empty() {
        return Err(CliError::new("request_not_found", "no requests in file", 3).at(&args.file, None));
    }
    let include = match (&args.include[..], format) {
        ([], Format::Human) => vec![Part::Body],
        ([], _) => vec![Part::Headers, Part::Body, Part::Timing],
        (parts, _) => parts.to_vec(),
    };
    let (env, mut overrides, env_name) = environment(&loaded, &args.env)?;
    // Prompted values; the executor's secrets are added per request.
    let mut secrets: Vec<String> = vec![];
    // Nobody answers a prompt for an agent, not even in a terminal faked with script(1).
    let agent = crate::agent();
    let interactive = !agent && !args.non_interactive && !stdin && std::io::stdin().is_terminal();
    if agent && !args.dry_run {
        let whole_file = args.requests.is_empty() && !stdin && !args.all;
        let prod = env_name.as_deref().filter(|n| crate::settings().env.is_prod(n));
        authorize_agent(&loaded, &indices, whole_file, prod)?;
    }
    let exec = crate::executor_with(env_name.as_deref(), args.timeout);
    let mut stop = Stop::new(!args.dry_run);

    let mut exit = 0;
    let mut items = vec![];
    for (n, &index) in indices.iter().enumerate() {
        let req = &loaded.file.requests[index];
        let mut stopped = false;
        let outcome = ask(req, &loaded, &mut overrides, &mut secrets, interactive, &mut stop).and_then(|()| {
            let cx = Context { path: &loaded.path, file: &loaded.file, env: &env, overrides: &overrides };
            let result = if args.dry_run {
                exec.prepare(&cx, index).map(Outcome::Dry)
            } else {
                match stop.run(exec.run(&cx, index)) {
                    Some(r) => r.map(|ex| Outcome::Done(Box::new(ex))),
                    None => {
                        stopped = true;
                        let e = CliError::new("cancelled", "stopped by SIGINT / SIGTERM", CANCELLED);
                        return Err(e.at(&loaded.path, Some(req.request_line)));
                    }
                }
            };
            result.map_err(|e| exec_error(e, &loaded, req))
        });
        // Tokens may have been acquired by this request.
        let cx = Context { path: &loaded.path, file: &loaded.file, env: &env, overrides: &overrides };
        for s in exec.secrets(&cx) {
            if !secrets.contains(&s) {
                secrets.push(s);
            }
        }
        let code = match &outcome {
            Ok(Outcome::Done(ex)) if args.fail_on_status && ex.response.status >= 400 => 1,
            Ok(Outcome::Done(ex)) if ex.tests.iter().any(|t| !t.passed) => 1,
            Ok(_) => 0,
            Err(e) => e.exit,
        };
        exit = exit.max(code);
        let warnings = warnings(&loaded, req);
        let out = Out { args: &args, include: &include, secrets: &secrets };
        match format {
            Format::Human => {
                if n > 0 {
                    println!();
                }
                out.human(req, &outcome, &warnings);
            }
            Format::Json | Format::Jsonl => {
                let item = out.json(req, &outcome, &warnings)?;
                if format == Format::Jsonl {
                    println!("{item}");
                } else {
                    items.push(item);
                }
            }
        }
        if stopped || (code != 0 && args.fail_fast) {
            break;
        }
    }
    if format == Format::Json {
        match <[Value; 1]>::try_from(items) {
            Ok([one]) => println!("{one}"),
            Err(many) => println!("{}", Value::Array(many)),
        }
    }
    Ok(exit)
}

/// Request blocks from stdin: they belong to no file, so the path is empty (relative paths in
/// them start at the working directory, History's `file` is empty).
fn load_stdin() -> Result<Loaded, CliError> {
    let mut src = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut src).map_err(|e| CliError::new("bad_input", e.to_string(), 3))?;
    Ok(from_stdin(src))
}

pub(crate) fn from_stdin(src: String) -> Loaded {
    Loaded { path: PathBuf::new(), file: http_syntax::parse(&src), src }
}

/// Exit code of a run stopped by SIGINT / SIGTERM (the Unix convention for SIGINT).
const CANCELLED: u8 = 130;

type Signals = Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>;

/// SIGINT / SIGTERM during `run`: a request in flight is dropped (which aborts it and removes its
/// History marker) and the run stops; at a prompt they exit at once with 130.
/// Without handlers (`--dry-run`, or they could not be installed) signals keep their default.
// ponytail: no second-signal handler; after the first one nothing is awaited, the run prints and exits.
struct Stop {
    rt: tokio::runtime::Runtime,
    signals: Signals,
}

impl Stop {
    fn new(install: bool) -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        let signals = install.then(|| {
            let _rt = rt.enter();
            signal(SignalKind::interrupt()).ok().zip(signal(SignalKind::terminate()).ok())
        });
        Self { rt, signals: signals.flatten() }
    }

    /// `None` when a signal stopped it.
    fn run<F: Future>(&mut self, f: F) -> Option<F::Output> {
        let Self { rt, signals } = self;
        rt.block_on(async {
            tokio::select! {
                r = f => Some(r),
                _ = received(signals) => None,
            }
        })
    }

    /// Blocking terminal input; a signal exits at once, as it would without handlers.
    fn prompt<T: Send + 'static>(&mut self, f: impl FnOnce() -> T + Send + 'static) -> T {
        if self.signals.is_none() {
            return f();
        }
        let Self { rt, signals } = self;
        rt.block_on(async {
            tokio::select! {
                r = tokio::task::spawn_blocking(f) => r.expect("prompt"),
                _ = received(signals) => std::process::exit(CANCELLED.into()),
            }
        })
    }
}

async fn received(s: &mut Signals) {
    match s {
        Some((int, term)) => tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} },
        None => std::future::pending().await,
    }
}

fn read_line() -> std::io::Result<String> {
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).map(|_| s.trim_end_matches(['\r', '\n']).to_string())
}

/// Methods that don't change anything on the server.
const SAFE: [&str; 3] = ["GET", "HEAD", "OPTIONS"];

/// The requests that may change data (not GET / HEAD / OPTIONS), shown as `METHOD name` or
/// `METHOD :LINE`.
pub(crate) fn risky<'a>(reqs: impl IntoIterator<Item = &'a Request>) -> Vec<(usize, String)> {
    reqs.into_iter()
        .filter(|r| !SAFE.contains(&r.method.to_ascii_uppercase().as_str()))
        .map(|r| (r.request_line, format!("{} {}", r.method, r.name.clone().unwrap_or_else(|| format!(":{}", r.request_line)))))
        .collect()
}

/// What an agent may not send, refused before anything runs (exit 4); the user runs it.
/// In a production environment (`env.prod_pattern`) only GET / HEAD / OPTIONS go out, so a
/// response can't talk the agent into a change there. A whole file (`whole_file`: no requests
/// named, no `--all`) runs only when nothing in it changes data.
fn authorize_agent(loaded: &Loaded, indices: &[usize], whole_file: bool, prod: Option<&str>) -> Result<(), CliError> {
    let found = risky(indices.iter().map(|&i| &loaded.file.requests[i]));
    let Some(&(line, _)) = found.first() else { return Ok(()) };
    let list = found.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>().join(", ");
    let err = |code, msg: String| CliError::new(code, msg, 4).at(&loaded.path, Some(line));
    if let Some(env) = prod {
        return Err(err(
            "protected_refused",
            format!("environment '{env}' is production (env.prod_pattern): an agent sends only GET / HEAD / OPTIONS there, not {list}"),
        )
        .hint("ask the user to run it"));
    }
    if whole_file {
        return Err(err("confirmation_required", format!("the file has requests that may change data ({list})"))
            .hint("name the requests to run, or ask the user and pass --all"));
    }
    Ok(())
}

/// `@prompt` values (hidden input for secret-looking names) and `@note` confirmation.
fn ask(
    req: &Request,
    loaded: &Loaded,
    overrides: &mut HashMap<String, String>,
    secrets: &mut Vec<String>,
    interactive: bool,
    stop: &mut Stop,
) -> Result<(), CliError> {
    for d in req.directives.iter().filter(|d| d.name == "prompt") {
        let value = d.value.as_deref().unwrap_or("");
        let (var, desc) = value.split_once(char::is_whitespace).map_or((value, ""), |(v, d)| (v, d.trim()));
        if var.is_empty() || overrides.contains_key(var) {
            continue;
        }
        if !interactive {
            return Err(CliError::new("undefined_variable", format!("@prompt '{var}' has no value"), 3)
                .at(&loaded.path, Some(d.line))
                .hint(format!("pass --var {var}=…")));
        }
        let label = if desc.is_empty() { format!("{var}: ") } else { format!("{var} ({desc}): ") };
        let lower = var.to_ascii_lowercase();
        let secret = ["pass", "secret", "token", "key"].iter().any(|s| lower.contains(s));
        let answer = if secret {
            stop.prompt(move || rpassword::prompt_password(label))
        } else {
            eprint!("{label}");
            stop.prompt(read_line)
        }
        .map_err(|e| CliError::new("prompt_failed", e.to_string(), 3))?;
        if secret && !answer.is_empty() {
            secrets.push(answer.clone());
        }
        overrides.insert(var.to_string(), answer);
    }
    if let Some(note) = req.directive("note") {
        let what = format!("{} {}", req.method, req.label());
        let refuse = |code, msg: &str| CliError::new(code, format!("{what}: {msg}"), 4).at(&loaded.path, Some(note.line));
        if !interactive {
            return Err(refuse("confirmation_required", "marked @note, needs confirmation").hint("run in a terminal to confirm"));
        }
        eprint!("{} {what}{}. Send? [y/N] ", paint("@note", YELLOW, true), note.value.as_deref().map(|v| format!(" — {v}")).unwrap_or_default());
        let yes = stop.prompt(read_line).is_ok_and(|a| matches!(a.trim(), "y" | "Y" | "yes"));
        if !yes {
            return Err(refuse("cancelled", "not confirmed"));
        }
    }
    Ok(())
}

pub(crate) fn exec_error(e: Error, loaded: &Loaded, req: &Request) -> CliError {
    exec_error_at(e, &loaded.path, Some(req.request_line))
}

/// An executor error not tied to a request line (`respite auth`).
pub(crate) fn exec_error_plain(e: Error, path: &std::path::Path) -> CliError {
    exec_error_at(e, path, None)
}

fn exec_error_at(e: Error, path: &std::path::Path, line: Option<usize>) -> CliError {
    let at = |e: CliError| e.at(path, line);
    match e {
        Error::Auth { id, message } => {
            at(CliError::new("auth_failed", format!("auth '{id}': {message}"), 3).hint("see Security.Auth in the env files; `respite env show <env>`"))
        }
        Error::Resolve(r) => {
            let (code, hint) = match &r {
                ResolveError::Undefined(v) => ("undefined_variable", format!("define @{v} = … in the file, add it to an env file, or pass --var {v}=…")),
                ResolveError::Reference(v) => ("unresolved_reference", format!("run the request '{}' first", v.split('.').next().unwrap_or(v))),
                ResolveError::Cycle(_) => ("cyclic_variable", "break the cycle between file variables".into()),
                ResolveError::Dynamic(_) => ("invalid_dynamic_variable", "see `{{$…}}` syntax in the docs".into()),
            };
            at(CliError::new(code, r.to_string(), 3).hint(hint))
        }
        Error::File(p, io) => at(CliError::new("file_not_found", format!("{}: {io}", p.display()), 3)),
        Error::Http(h) if h.is_timeout() => at(CliError::new("timeout", h.to_string(), 2)),
        Error::Http(h) => at(CliError::new("network_error", error_chain(&h), 2)),
        Error::BadRequest(m) => at(CliError::new("bad_request", m, 3)),
        Error::DependencyCycle(n) => at(CliError::new("dependency_cycle", format!("request dependency cycle through '{n}'"), 3)),
    }
}

/// reqwest's top-level message hides the cause ("error sending request"); include it.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s += &format!(": {c}");
        src = c.source();
    }
    s
}

fn warnings(loaded: &Loaded, req: &Request) -> Vec<&'static str> {
    let mut w: Vec<&'static str> =
        loaded.file.diagnostics.iter().filter(|d| req.lines.contains(&d.line) && d.code == "scripts_not_supported").map(|d| d.code).collect();
    w.dedup();
    w
}

struct Out<'a> {
    args: &'a RunArgs,
    include: &'a [Part],
    secrets: &'a [String],
}

impl Out<'_> {
    fn has(&self, p: Part) -> bool {
        self.include.contains(&p)
    }

    fn mask(&self, s: &str) -> String {
        self.secrets.iter().fold(s.to_string(), |acc, sec| acc.replace(sec.as_str(), MASK))
    }

    /// Body for output: JSONPath matches, else JSON value / text, capped by `--max-body`.
    fn body(&self, body: &[u8], masked: bool, pretty: bool) -> Result<(Value, bool), CliError> {
        let text = String::from_utf8_lossy(body);
        let text = if masked { self.mask(&text) } else { text.into_owned() };
        let parsed = serde_json::from_str::<Value>(&text).ok();
        if let Some(jp) = &self.args.jsonpath {
            let path = serde_json_path::JsonPath::parse(jp)
                .map_err(|e| CliError::new("bad_argument", format!("--jsonpath: {e}"), 3))?;
            let json = parsed.ok_or_else(|| CliError::new("bad_argument", "--jsonpath needs a JSON body", 3))?;
            return Ok((Value::Array(path.query(&json).all().into_iter().cloned().collect()), false));
        }
        let max = self.args.max_body.unwrap_or(usize::MAX);
        if text.len() > max {
            return Ok((Value::String(truncate(&text, max).to_string()), true));
        }
        Ok(match parsed {
            Some(v) if pretty => (Value::String(serde_json::to_string_pretty(&v).unwrap_or(text)), false),
            Some(v) => (v, false),
            None => (Value::String(text), false),
        })
    }

    fn human(&self, req: &Request, outcome: &Result<Outcome, CliError>, warnings: &[&str]) {
        for w in warnings {
            eprintln!("{} {w}: scripts are not run in this version", paint("warning:", YELLOW, true));
        }
        // Imported blocks are titled "METHOD /path" already.
        let label = req.label();
        let title = if label.starts_with(&format!("{} ", req.method)) { label } else { format!("{} {label}", req.method) };
        let title = paint(&title, BOLD, false);
        match outcome {
            Err(e) => {
                println!("{title}");
                e.print(true);
            }
            Ok(Outcome::Dry(sent)) => {
                println!("{title}  {}", paint("(dry run)", DIM, false));
                println!("{} {}", sent.method, sent.url);
                sent.headers.iter().for_each(|(n, v)| println!("{n}: {v}"));
                if !sent.body.is_empty() {
                    println!("\n{}", String::from_utf8_lossy(&sent.body));
                }
            }
            Ok(Outcome::Done(ex)) => {
                let r = &ex.response;
                if !ex.dependencies.is_empty() {
                    println!("{}", paint(&format!("↳ ran first: {}", ex.dependencies.join(", ")), DIM, false));
                }
                let status = format!("{} {} · {} ms · {}", r.status, r.reason, r.total.as_millis(), size(r.body.len()));
                println!("{title}  {}", paint(&status, status_color(r.status), false));
                for t in &ex.tests {
                    match t.passed {
                        true => println!("{} {}", paint("✓", GREEN, false), t.text),
                        false => println!("{} {}  {}", paint("✗", RED, true), t.text, paint(&t.detail, DIM, false)),
                    }
                }
                if self.has(Part::Headers) {
                    r.headers.iter().for_each(|(n, v)| println!("{}", paint(&format!("{n}: {v}"), DIM, false)));
                }
                if self.has(Part::Timing) {
                    println!("{}", paint(&format!("ttfb {} ms · total {} ms · {}", r.ttfb.as_millis(), r.total.as_millis(), r.http_version), DIM, false));
                }
                if self.has(Part::Body) && !r.body.is_empty() {
                    match self.body(&r.body, false, true) {
                        Ok((Value::String(s), cut)) => {
                            println!("{s}");
                            if cut {
                                println!("{}", paint(&format!("… truncated ({} total)", size(r.body.len())), DIM, false));
                            }
                        }
                        Ok((v, _)) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                        Err(e) => e.print(true),
                    }
                }
            }
        }
    }

    fn json(&self, req: &Request, outcome: &Result<Outcome, CliError>, warnings: &[&str]) -> Result<Value, CliError> {
        let mut item = json!({
            "schema": "respite.run/v1",
            "file": if self.args.file.as_os_str() == "-" { String::new() } else { self.args.file.display().to_string() },
            "request": { "name": req.name, "line": req.request_line, "method": req.method },
            "warnings": warnings,
        });
        match outcome {
            Err(e) => {
                item["error"] = e.json()["error"].clone();
            }
            Ok(Outcome::Dry(sent)) => {
                self.request_json(&mut item, sent);
                item["request"]["body"] = Value::String(self.mask(&String::from_utf8_lossy(&sent.body)));
                item["dry_run"] = Value::Bool(true);
            }
            Ok(Outcome::Done(ex)) => {
                self.request_json(&mut item, &ex.request);
                let r = &ex.response;
                let mut res = json!({ "status": r.status, "reason": r.reason, "http_version": r.http_version, "size_bytes": r.body.len() });
                if self.has(Part::Headers) {
                    res["headers"] = Value::Object(self.headers(&r.headers, false));
                }
                if self.has(Part::Body) {
                    let (body, cut) = self.body(&r.body, true, false)?;
                    (res["body"], res["body_truncated"]) = (body, Value::Bool(cut));
                }
                item["response"] = res;
                if self.has(Part::Timing) {
                    item["timing_ms"] = json!({ "ttfb": r.ttfb.as_millis() as u64, "total": r.total.as_millis() as u64 });
                }
                item["tests"] = ex
                    .tests
                    .iter()
                    .map(|t| json!({ "line": t.line, "assert": t.text, "passed": t.passed, "detail": t.detail }))
                    .collect();
                item["dependencies"] = json!(ex.dependencies);
                item["history_id"] = json!(ex.history_id);
            }
        }
        Ok(item)
    }

    fn request_json(&self, item: &mut Value, sent: &SentRequest) {
        item["request"]["method"] = json!(sent.method);
        item["request"]["url"] = json!(self.mask(&sent.url));
        item["request"]["headers"] = Value::Object(self.headers(&sent.headers, true));
    }

    /// Repeated names joined with ", "; sensitive request headers masked.
    fn headers(&self, headers: &[(String, String)], request: bool) -> Map<String, Value> {
        let mut map = Map::new();
        for (n, v) in headers {
            let v = if request && SENSITIVE.iter().any(|s| n.eq_ignore_ascii_case(s)) { MASK.to_string() } else { self.mask(v) };
            match map.get_mut(n) {
                Some(Value::String(prev)) => *prev = format!("{prev}, {v}"),
                _ => {
                    map.insert(n.clone(), Value::String(v));
                }
            }
        }
        map
    }
}

fn size(n: usize) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1 << 20 => format!("{:.1} KB", n as f64 / 1024.),
        n => format!("{:.1} MB", n as f64 / (1 << 20) as f64),
    }
}

fn truncate(s: &str, max: usize) -> &str {
    let end = (0..=max.min(s.len())).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent: in a production environment only safe methods; a whole file with changing
    /// requests only with `--all` (whole_file false); safe requests always.
    #[test]
    fn agent_rules() {
        let loaded = from_stdin("# @name a\nGET /a\n\n###\n# @name mk\nPOST /b\n\n###\nHEAD /c\n".into());
        let code = |indices: &[usize], whole: bool, prod: Option<&str>| authorize_agent(&loaded, indices, whole, prod).err().map(|e| (e.code, e.exit));
        assert_eq!(code(&[0, 2], true, Some("prod")), None);
        assert_eq!(code(&[0, 1, 2], false, None), None);
        assert_eq!(code(&[0, 1, 2], true, None), Some(("confirmation_required", 4)));
        assert_eq!(code(&[1], false, Some("prod")), Some(("protected_refused", 4)));
        let e = authorize_agent(&loaded, &[0, 1], true, Some("prod")).unwrap_err();
        assert!(e.message.contains("POST mk") && e.message.contains("'prod'"), "{}", e.message);
        assert_eq!(e.line, Some(6));
    }
}
