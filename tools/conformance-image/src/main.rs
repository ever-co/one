//! The conformance image of the workload target seam (spec 024): the one program the compute
//! conformance suite deploys on every real adapter (a node sandbox, a cluster sandbox).
//!
//! One static binary, called by several names:
//!
//! - as `conformance` (the image's entrypoint) it is the process under test. It writes two lines
//!   when it starts, then behaves as `EVER_CONFORMANCE_BEHAVIOR` says:
//!   - `healthy` (or unset): listens on port 8080 and answers `GET /ready` with 200;
//!   - `probe-fails`: listens, and answers `GET /ready` with 503, for ever;
//!   - `crash-loop`: exits with code 3 right away, every time.
//!   It ends at once on `SIGTERM`, so a rollout never waits for a grace period.
//! - as `echo`, `cat` and `printenv` it is those commands, which the suite runs inside the
//!   process (`exec`).
//!
//! It is test infrastructure: never part of the product, never published.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

const BEHAVIOR_ENV: &str = "EVER_CONFORMANCE_BEHAVIOR";
const BUILD_ENV: &str = "EVER_CONFORMANCE_BUILD";
const PORT: u16 = 8080;

fn main() -> ExitCode {
    let mut args = std::env::args();
    let called_as = args
        .next()
        .map(|a| a.rsplit('/').next().unwrap_or_default().to_owned())
        .unwrap_or_default();
    let rest: Vec<String> = args.collect();
    match called_as.as_str() {
        "echo" => echo(&rest),
        "cat" => cat(&rest),
        "printenv" => printenv(&rest),
        _ => serve(),
    }
}

fn echo(args: &[String]) -> ExitCode {
    println!("{}", args.join(" "));
    ExitCode::SUCCESS
}

fn cat(files: &[String]) -> ExitCode {
    let mut out = std::io::stdout().lock();
    if files.is_empty() {
        return match std::io::copy(&mut std::io::stdin().lock(), &mut out) {
            Ok(_) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    for file in files {
        match std::fs::read(file) {
            Ok(bytes) if out.write_all(&bytes).is_ok() => {}
            _ => {
                eprintln!("cat: {file}: cannot be read");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

fn printenv(names: &[String]) -> ExitCode {
    if names.is_empty() {
        for (name, value) in std::env::vars() {
            println!("{name}={value}");
        }
        return ExitCode::SUCCESS;
    }
    let mut found = ExitCode::SUCCESS;
    for name in names {
        match std::env::var(name) {
            Ok(value) => println!("{value}"),
            Err(_) => found = ExitCode::FAILURE,
        }
    }
    found
}

fn serve() -> ExitCode {
    let behavior = std::env::var(BEHAVIOR_ENV).unwrap_or_else(|_| "healthy".to_owned());
    let build = std::env::var(BUILD_ENV).unwrap_or_else(|_| "unknown".to_owned());
    println!("conformance: starting (build {build}, behavior {behavior})");
    if behavior == "crash-loop" {
        println!("conformance: crashing, as asked");
        return ExitCode::from(3);
    }
    // End at once when asked to: as process 1 of a container, a signal without a handler is
    // ignored, and the container would only end when its grace period does.
    if ctrlc::set_handler(|| std::process::exit(0)).is_err() {
        eprintln!("conformance: no signal handler; a stop will wait for the grace period");
    }
    let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("conformance: cannot listen on {PORT}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("conformance: listening on port {PORT}");
    let ready = behavior != "probe-fails";
    for stream in listener.incoming().flatten() {
        let build = build.clone();
        std::thread::spawn(move || answer(stream, ready, &build));
    }
    ExitCode::SUCCESS
}

/// Answers one request: `/ready` says whether the process is ready, `/` names the build.
fn answer(mut stream: TcpStream, ready: bool, build: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut first = String::new();
    {
        let mut reader = BufReader::new(std::io::Read::by_ref(&mut stream).take(8192));
        if reader.read_line(&mut first).is_err() {
            return;
        }
        // The rest of the head: read to the blank line, so the peer sees a clean close.
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
            line.clear();
        }
    }
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    let (status, body) = match path.split('?').next().unwrap_or("/") {
        "/ready" if ready => ("200 OK", "ready\n".to_owned()),
        "/ready" => ("503 Service Unavailable", "not ready\n".to_owned()),
        "/" => ("200 OK", format!("conformance {build}\n")),
        _ => ("404 Not Found", "not found\n".to_owned()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
