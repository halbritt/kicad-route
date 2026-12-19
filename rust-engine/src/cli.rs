//! Process boundary only. Routing-library panics still unwind to their caller.
use kicad_route_engine::{
    identity::MAX_REQUEST_BYTES,
    model::{Failure, Output, Status},
};
use std::{
    ffi::OsString,
    fs,
    io::{BufWriter, ErrorKind, Read, Write},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

// Best effort identity recovery is only for an edit-free panic result. It does
// not validate input or confer permission to apply any result.
fn recover_source_id(bytes: &[u8]) -> String {
    if bytes.len() > MAX_REQUEST_BYTES {
        return String::new();
    }
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            v.get("source_id")
                .and_then(|s| s.as_str())
                .filter(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn write_output(path: &Path, output: &Output) -> std::io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("output path needs a filename"))?
        .to_string_lossy();
    let pid = std::process::id();
    let (temporary, mut f) = {
        let mut opened = None;
        for _ in 0..64 {
            let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let candidate = path.with_file_name(format!(".{name}.{pid}.{nanos}.{seq}.tmp"));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    opened = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        opened.ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::AlreadyExists,
                "could not allocate unique temporary output file",
            )
        })?
    };
    let result = (|| {
        // Serde emits many short tokens. Surface any buffered I/O error
        // before syncing the file and publishing it under its final name.
        {
            let mut writer = BufWriter::new(&mut f);
            serde_json::to_writer_pretty(&mut writer, output)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        f.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
/// Writes one diagnostic line to standard error; a closed stream must not replace the exit status.
fn write_stderr_line(text: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

fn parse_threads_value(raw: &str) -> Result<usize, String> {
    if raw == "auto" {
        return Ok(kicad_route_engine::resolve_thread_count(None));
    }
    match raw.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "invalid --threads value {raw:?}: expected 'auto' or positive integer"
        )),
    }
}

pub(crate) fn run_main(args: &[OsString]) -> u8 {
    if args
        .get(1)
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stdout().lock(),
                "usage: kicad-route-engine [--threads <N|auto>] <INPUT.json> <OUTPUT.json>"
            );
        }
        return kicad_route_engine::orchestration::run_cli(&args[1..2]);
    }
    if args.get(1).is_some_and(|arg| arg == "route-native") {
        return kicad_route_engine::orchestration::run_cli(&args[2..]);
    }
    let mut threads = 1usize;
    let mut forwarded = Vec::with_capacity(args.len());
    if let Some(prog) = args.first() {
        forwarded.push(prog.clone());
    }
    let mut i = 1usize;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        if arg == "--threads" {
            let Some(val) = args.get(i + 1) else {
                write_stderr_line(
                    "missing value for --threads; expected 'auto' or positive integer",
                );
                return 8;
            };
            match parse_threads_value(&val.to_string_lossy()) {
                Ok(n) => threads = n,
                Err(msg) => {
                    write_stderr_line(&msg);
                    return 8;
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--threads=") {
            match parse_threads_value(val) {
                Ok(n) => threads = n,
                Err(msg) => {
                    write_stderr_line(&msg);
                    return 8;
                }
            }
            i += 1;
            continue;
        }
        forwarded.push(args[i].clone());
        i += 1;
    }
    run(&forwarded, |bytes| {
        kicad_route_engine::run_json_with_threads(bytes, threads)
    })
}

pub(crate) fn run(args: &[OsString], executor: impl FnOnce(&[u8]) -> Output) -> u8 {
    let same_file = args.len() == 3
        && (args[1] == args[2]
            || fs::canonicalize(&args[1])
                .ok()
                .zip(fs::canonicalize(&args[2]).ok())
                .is_some_and(|(a, b)| a == b));
    if args.len() != 3 || same_file {
        write_stderr_line("usage: kicad-route-engine INPUT.json OUTPUT.json (distinct paths); no fresh result established");
        return 8;
    }
    let bytes: std::io::Result<Vec<u8>> = (|| {
        let mut bytes = Vec::new();
        fs::File::open(&args[1])?
            .take((MAX_REQUEST_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    })();
    let output = match bytes {
        Ok(bytes) => match catch_unwind(AssertUnwindSafe(|| executor(&bytes))) {
            Ok(output) => output,
            Err(_) => {
                let failure = Failure::new(
                    Status::InternalError,
                    "routing executor panicked; edits discarded; expansion/work counters unavailable (reported as 0)",
                );
                let mut output = Output::failure(recover_source_id(&bytes), failure);
                output.request_sha256 = kicad_route_engine::request_sha256(&bytes);
                output
            }
        },
        Err(e) => Output::failure(
            String::new(),
            Failure::new(Status::Invalid, format!("cannot read input: {e}")),
        ),
    };
    if let Err(e) = write_output(Path::new(&args[2]), &output) {
        write_stderr_line(&format!("cannot publish output: {e}; no fresh result established; destination may still contain an older result"));
        return 8;
    }
    match output.status {
        Status::Complete => 0,
        Status::BudgetExhausted => 4,
        Status::WorkExhausted => 5,
        Status::AdmissionExceeded
        | Status::JournalExhausted
        | Status::NestingExhausted
        | Status::OperationTimeout
        | Status::Cancelled => 6,
        Status::Unroutable => 3,
        Status::InternalError => 7,
        Status::Invalid | Status::Unsupported => 2,
    }
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
