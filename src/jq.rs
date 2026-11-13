//! jq filters, evaluated with jaq in a sandboxed child process.
//!
//! Filters come from the model and are untrusted. Evaluating one in the server
//! process could exhaust its memory or overflow its stack (neither can be caught),
//! so every filter runs in a fresh child process of this same executable
//! (`web-search-mcp jq-worker`). The child gets an empty environment, an address
//! space limit, a CPU time limit, no permission to open files or start processes,
//! and is killed when the wall-clock limit passes. jaq itself has no file or
//! network functions; module loading is disabled and `env` / `$ENV` are `{}`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

/// The argument that starts the worker instead of the server.
pub const WORKER_ARG: &str = "jq-worker";

/// Longest accepted filter, in bytes.
pub const MAX_FILTER_BYTES: usize = 16 * 1024;

const EXIT_COMPILE: i32 = 3;
const EXIT_INPUT: i32 = 4;
const EXIT_RUNTIME: i32 = 5;
/// abort(), e.g. after a failed allocation or a stack overflow.
const EXIT_ABORTED: i32 = 6;
const MAX_STDERR_BYTES: usize = 4096;

// ---------------------------------------------------------------------------
// Evaluation (runs inside the worker; also used directly by unit tests)
// ---------------------------------------------------------------------------

fn position(code: &str, rest: &str) -> String {
    let offset = code.len().saturating_sub(rest.len());
    let near: String = rest.chars().take(20).collect();
    if near.is_empty() {
        format!("at end of filter (offset {offset})")
    } else {
        format!("at offset {offset} near {near:?}")
    }
}

fn load_error(code: &str, error: &jaq_core::load::Error<&str>) -> String {
    use jaq_core::load::Error;
    let expected = |expect: &str, rest: &str| format!("expected {expect} {}", position(code, rest));
    match error {
        Error::Io(errors) => errors.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>().join("; "),
        Error::Lex(errors) => format!(
            "jq syntax error: {}",
            errors.iter().map(|(e, rest)| expected(e.as_str(), rest)).collect::<Vec<_>>().join("; ")
        ),
        Error::Parse(errors) => format!(
            "jq syntax error: {}",
            errors.iter().map(|(e, rest)| expected(e.as_str(), rest)).collect::<Vec<_>>().join("; ")
        ),
    }
}

type Compiled = jaq_core::compile::Filter<jaq_core::Native<jaq_core::data::JustLut<jaq_json::Val>>>;

fn compile(code: &str) -> Result<Compiled, String> {
    use jaq_core::Compiler;
    use jaq_core::load::{Arena, File, Loader};

    if code.len() > MAX_FILTER_BYTES {
        return Err(format!("jq filter is longer than {MAX_FILTER_BYTES} bytes"));
    }
    // Only the definitions; `env` is replaced with a constant so the filter can
    // never see the process environment, even if one were inherited.
    let defs = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs())
        .chain(jaq_core::load::parse("def env: {};", |p| p.defs()).expect("valid definition"));
    let funs = jaq_core::funs().chain(jaq_std::funs()).chain(jaq_json::funs()).filter(|(name, _, _)| *name != "env");

    let loader = Loader::new(defs); // its default reader refuses to load modules
    let arena = Arena::default();
    let modules = loader
        .load(&arena, File { code, path: () })
        .map_err(|errors| errors.iter().map(|(_, e)| load_error(code, e)).collect::<Vec<_>>().join("; "))?;
    // `import "x" as $x` names a data file that the embedder would read; refuse it.
    jaq_core::load::import(&modules, |import| {
        Err(format!("cannot import {:?}: module loading not supported", import.path))
    })
    .map_err(|errors| errors.iter().map(|(_, e)| load_error(code, e)).collect::<Vec<_>>().join("; "))?;
    Compiler::default().with_funs(funs).with_global_vars(["$ENV"]).compile(modules).map_err(|errors| {
        let messages: Vec<String> = errors
            .iter()
            .flat_map(|(_, errs)| errs.iter().map(|(name, kind)| format!("undefined {} {name}", kind.as_str())))
            .collect();
        format!("jq compile error: {}", messages.join("; "))
    })
}

/// Checks that a trusted filter (from config.toml) compiles, without running it.
/// Untrusted filters are only ever parsed in the worker: a deeply nested filter
/// can overflow the parser's stack.
pub fn check_syntax(code: &str) -> Result<(), String> {
    compile(code).map(drop)
}

/// Compiles `code` and runs it on the JSON text `input`, returning each output
/// pretty-printed on its own line(s). Errors are returned with a message and
/// the worker exit code that represents them.
pub fn evaluate(code: &str, input: &[u8], out: &mut dyn Write) -> Result<(), (i32, String)> {
    use jaq_core::{Ctx, Vars, data};
    use jaq_json::Val;

    let filter = compile(code).map_err(|message| (EXIT_COMPILE, message))?;
    let input =
        jaq_json::read::parse_single(input).map_err(|e| (EXIT_INPUT, format!("input is not valid JSON: {e}")))?;
    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([Val::obj(Default::default())]));
    let pp = jaq_json::write::Pp { indent: Some("  ".to_owned()), sep_space: true, ..Default::default() };
    let io_error = |e: std::io::Error| (EXIT_RUNTIME, format!("cannot write output: {e}"));
    for item in filter.id.run((ctx, input)) {
        match item {
            Ok(value) => {
                jaq_json::write::write(out, &pp, 0, &value).map_err(io_error)?;
                out.write_all(b"\n").map_err(io_error)?;
            }
            Err(exn) => match exn.get_err() {
                Ok(error) => return Err((EXIT_RUNTIME, format!("jq error: {error}"))),
                Err(_halt) => break, // halt / halt_error: stop with the outputs so far
            },
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Worker process
// ---------------------------------------------------------------------------

fn set_limit(resource: libc::__rlimit_resource_t, value: u64) -> Result<(), String> {
    let limit = libc::rlimit { rlim_cur: value as libc::rlim_t, rlim_max: value as libc::rlim_t };
    // SAFETY: setrlimit only reads the struct passed by reference.
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(format!("setrlimit({resource}) failed: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

extern "C" fn exit_on_abort(_signal: libc::c_int) {
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(EXIT_ABORTED) }
}

/// Turns abort() into a plain exit. Otherwise the kernel may hand the dying
/// process to a core dump helper (apport, systemd-coredump), which can take
/// seconds on a Raspberry Pi even with RLIMIT_CORE = 0.
fn exit_instead_of_core_dump() -> Result<(), String> {
    // SAFETY: a zeroed sigaction is valid; the handler only calls _exit. SA_ONSTACK
    // lets it run on the alternate stack after a stack overflow.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = exit_on_abort as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGABRT, &action, std::ptr::null_mut()) != 0 {
            return Err(format!("sigaction failed: {}", std::io::Error::last_os_error()));
        }
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    Ok(())
}

fn sandbox(max_memory_bytes: u64, cpu_seconds: u64) -> Result<(), String> {
    exit_instead_of_core_dump()?;
    set_limit(libc::RLIMIT_AS, max_memory_bytes)?;
    set_limit(libc::RLIMIT_CPU, cpu_seconds)?;
    set_limit(libc::RLIMIT_CORE, 0)?;
    set_limit(libc::RLIMIT_FSIZE, 0)?; // no writing to files (pipes are unaffected)
    set_limit(libc::RLIMIT_NPROC, 0)?; // no fork/exec
    set_limit(libc::RLIMIT_NOFILE, 3)?; // stdin, stdout and stderr only: no files or sockets
    Ok(())
}

/// Entry point of `web-search-mcp jq-worker <max_memory_bytes> <cpu_seconds> <filter>`.
/// Reads the input JSON from stdin and writes the outputs to stdout.
pub fn worker_main(args: &[String]) -> ExitCode {
    let fail = |code: i32, message: &str| {
        let _ = std::io::stderr().write_all(message.as_bytes());
        ExitCode::from(code as u8)
    };
    let [memory, cpu, filter] = args else {
        return fail(2, "usage: jq-worker <max_memory_bytes> <cpu_seconds> <filter>");
    };
    let (Ok(memory), Ok(cpu)) = (memory.parse::<u64>(), cpu.parse::<u64>()) else {
        return fail(2, "invalid limits");
    };
    if let Err(e) = sandbox(memory, cpu) {
        return fail(2, &e);
    }
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().lock().read_to_end(&mut input) {
        return fail(EXIT_INPUT, &format!("cannot read input: {e}"));
    }
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    let result = evaluate(filter, &input, &mut out);
    let flushed = out.flush();
    match (result, flushed) {
        (Err((code, message)), _) => fail(code, &message),
        (Ok(()), Err(e)) => fail(EXIT_RUNTIME, &format!("cannot write output: {e}")),
        (Ok(()), Ok(())) => ExitCode::SUCCESS,
    }
}

// ---------------------------------------------------------------------------
// Runner (server side)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct JqLimits {
    pub timeout: Duration,
    pub max_memory_bytes: u64,
    pub max_output_bytes: usize,
    pub max_concurrent: usize,
}

pub struct JqRunner {
    exe: PathBuf,
    limits: JqLimits,
    slots: Arc<Semaphore>,
}

/// Reads at most `limit` bytes; `Err(())` if the stream has more.
async fn read_limited(mut reader: impl AsyncRead + Unpin, limit: usize) -> std::io::Result<Result<Vec<u8>, ()>> {
    let mut data = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(Ok(data));
        }
        if data.len() + n > limit {
            return Ok(Err(()));
        }
        data.extend_from_slice(&chunk[..n]);
    }
}

/// Reads up to `limit` bytes and discards the rest, so the writer never blocks.
async fn read_head(mut reader: impl AsyncRead + Unpin, limit: usize) -> Vec<u8> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let room = limit.saturating_sub(data.len());
        data.extend_from_slice(&chunk[..n.min(room)]);
    }
    data
}

impl JqRunner {
    /// `exe` is this program (normally /proc/self/exe), started with `jq-worker`.
    pub fn new(exe: PathBuf, limits: JqLimits) -> JqRunner {
        let slots = Arc::new(Semaphore::new(limits.max_concurrent.max(1)));
        JqRunner { exe, limits, slots }
    }

    pub fn limits(&self) -> &JqLimits {
        &self.limits
    }

    /// Runs `filter` on the JSON text `input` and returns the pretty-printed outputs.
    pub async fn run(&self, filter: &str, input: Vec<u8>) -> Result<String, String> {
        let timeout = self.limits.timeout;
        let ms = timeout.as_millis();
        // Wait at most one time limit for a free slot; the filter then gets its full time limit.
        let _permit = match tokio::time::timeout(timeout, self.slots.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            _ => return Err(format!("the server is busy running other jq filters; try again (waited {ms} ms)")),
        };

        let cpu_seconds = timeout.as_secs() + 1;
        let mut child = tokio::process::Command::new(&self.exe)
            .arg(WORKER_ARG)
            .arg(self.limits.max_memory_bytes.to_string())
            .arg(cpu_seconds.to_string())
            .arg(filter)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start the jq worker: {e}"))?;

        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let max_output = self.limits.max_output_bytes;

        let work = async {
            let feed = async move {
                // A filter may finish without reading all input; a broken pipe is fine.
                let _ = stdin.write_all(&input).await;
                drop(stdin);
            };
            let (_, output, errors) =
                tokio::join!(feed, read_limited(stdout, max_output), read_head(stderr, MAX_STDERR_BYTES));
            (output, errors)
        };
        let (output, errors) = match tokio::time::timeout(timeout, work).await {
            Ok(result) => result,
            Err(_) => {
                let _ = child.kill().await;
                return Err(format!("jq filter stopped: exceeded the time limit of {ms} ms"));
            }
        };
        let output = match output {
            Ok(Ok(output)) => output,
            Ok(Err(())) => {
                let _ = child.kill().await;
                return Err(format!(
                    "jq output exceeds the server limit of {max_output} bytes; narrow the filter (select fewer fields or items)"
                ));
            }
            Err(e) => {
                let _ = child.kill().await;
                return Err(format!("cannot read jq output: {e}"));
            }
        };
        let status = match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
            Ok(Ok(status)) => status,
            _ => {
                let _ = child.kill().await;
                return Err("the jq worker did not exit".to_owned());
            }
        };
        let errors = String::from_utf8_lossy(&errors).trim().to_owned();
        if status.success() {
            return Ok(String::from_utf8_lossy(&output).trim_end().to_owned());
        }
        Err(self.describe_failure(status, &errors))
    }

    fn describe_failure(&self, status: ExitStatus, errors: &str) -> String {
        use std::os::unix::process::ExitStatusExt;
        if errors.contains("memory allocation") {
            return format!(
                "jq filter stopped: exceeded the memory limit of {} MB",
                self.limits.max_memory_bytes >> 20
            );
        }
        if errors.contains("overflowed its stack") {
            return "jq filter stopped: recursion too deep".to_owned();
        }
        match (status.code(), status.signal()) {
            (Some(EXIT_ABORTED), _) => format!("jq worker aborted: {errors}"),
            (Some(code), _) if errors.is_empty() => format!("jq worker failed with exit code {code}"),
            (Some(_), _) => errors.to_owned(),
            (None, Some(signal)) if signal == libc::SIGXCPU || signal == libc::SIGKILL => {
                format!("jq filter stopped: exceeded the time limit of {} ms", self.limits.timeout.as_millis())
            }
            (None, signal) => format!("jq worker crashed (signal {})", signal.unwrap_or(0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_filter(code: &str, input: &str) -> Result<String, String> {
        let mut out = Vec::new();
        evaluate(code, input.as_bytes(), &mut out).map_err(|(_, message)| message)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn runs_filters_and_pretty_prints() {
        assert_eq!(run_filter(".a", r#"{"a": [1, 2]}"#).unwrap(), "[\n  1,\n  2\n]\n");
        assert_eq!(run_filter(".[] | .x", r#"[{"x": 1}, {"x": "y"}]"#).unwrap(), "1\n\"y\"\n");
        assert_eq!(run_filter("[.[] | select(. > 1)] | length", "[1, 2, 3]").unwrap(), "2\n");
        assert_eq!(run_filter(r#"{b, a: (.c // "d")}"#, r#"{"b": 1}"#).unwrap(), "{\n  \"b\": 1,\n  \"a\": \"d\"\n}\n");
        assert_eq!(run_filter("map(ascii_downcase) | join(\",\")", r#"["A", "B"]"#).unwrap(), "\"a,b\"\n");
    }

    #[test]
    fn hides_the_environment() {
        assert_eq!(run_filter("$ENV", "null").unwrap(), "{}\n");
        assert_eq!(run_filter("env", "null").unwrap(), "{}\n");
        assert_eq!(run_filter("env.PATH", "null").unwrap(), "null\n");
    }

    #[test]
    fn refuses_modules() {
        let err = run_filter(r#"include "x"; ."#, "null").unwrap_err();
        assert!(err.contains("module loading not supported"), "{err}");
        let err = run_filter(r#"import "/etc/passwd" as $p; $p"#, "null").unwrap_err();
        assert!(err.contains("module loading not supported"), "{err}");
    }

    #[test]
    fn reports_errors() {
        assert!(run_filter(".[", "null").unwrap_err().starts_with("jq syntax error"));
        assert!(run_filter("nosuchfilter", "null").unwrap_err().contains("undefined filter nosuchfilter"));
        assert!(run_filter(".a", "[1]").unwrap_err().starts_with("jq error"));
        assert!(run_filter(".", "{").unwrap_err().starts_with("input is not valid JSON"));
        assert_eq!(run_filter("1, halt, 2", "null").unwrap(), "1\n");
    }
}
