//! Overlap the stock bridge's import and reference analysis with native
//! checks. Only the parent can release the two reads. No fact files cross
//! the operation boundary, and disconnection discards speculative work.
use super::*;

pub(super) fn args(
    config: &OperationConfig,
    bridge: &Path,
    before: &Path,
    candidate: &Path,
    output: &Path,
    prior: Option<&Path>,
) -> Vec<OsString> {
    let mut args = vec![
        "-B".into(),
        bridge.into(),
        "pour-facts".into(),
        before.into(),
        candidate.into(),
        output.into(),
    ];
    if let Some(prior) = prior {
        args.push("--prior-board".into());
        args.push(prior.into());
    }
    if let Some(pct) = config.pour_area_loss {
        args.push("--pour-area-loss".into());
        args.push(format!("{pct}").into());
    }
    if let Some(min_spokes) = config.pour_min_spokes {
        args.push("--pour-min-spokes".into());
        args.push(min_spokes.to_string().into());
    }
    args
}

// The worker can still be importing pcbnew when an unsuccessful solve
// returns. Closing stdin alone would leave us waiting for that import.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct Prepared<'scope> {
    _cancel: CancelOnDrop,
    before: PathBuf,
    output: PathBuf,
    writer: std::io::PipeWriter,
    handle: thread::ScopedJoinHandle<'scope, ChildRunOutcome>,
}

impl<'scope> Prepared<'scope> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        scope: &'scope thread::Scope<'scope, '_>,
        config: &OperationConfig,
        bridge: &Path,
        before: PathBuf,
        prior: Option<&Path>,
        stage: &Path,
        deadline: Instant,
        lease: Option<&'scope std::process::ChildStdin>,
    ) -> Option<Self> {
        // Python's os.fsdecode accepts raw Unix paths. Other platforms use
        // the serial argv-only protocol.
        if !cfg!(unix) {
            return None;
        }
        let (reader, writer) = std::io::pipe().ok()?;
        let output = stage.join("prepared-pour.json");
        let mut argv = args(config, bridge, &before, Path::new("-"), &output, prior);
        argv.push("--wait-for-boards".into());
        let program = config.python.clone();
        let limit = config.max_child_output_bytes;
        let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let abandoned = Arc::clone(&cancel.0);
        let handle = thread::Builder::new()
            .spawn_scoped(scope, move || {
                run_bounded_child_with_env(
                    &program,
                    &argv,
                    deadline,
                    limit,
                    lease,
                    &[],
                    reader.into(),
                    Some(&abandoned),
                )
            })
            .ok()?;
        Some(Self {
            _cancel: cancel,
            before,
            output,
            writer,
            handle,
        })
    }

    pub(super) fn ready(&mut self) {
        // A premature child exit is reported by finish, with its original
        // stderr, exit status and timeout/cancellation classification.
        let _ = self.writer.write_all(b"R");
    }

    pub(super) fn finish(
        mut self,
        before: &Path,
        candidate: &Path,
    ) -> Result<(ChildRunOutcome, PathBuf), (OperationStatus, String, Option<ChildProcessRecord>)>
    {
        if before != self.before {
            return Err((
                OperationStatus::InternalError,
                "pour reference changed during validation".into(),
                None,
            ));
        }
        // Exactly one candidate, chosen after DRC, including a repaired or
        // alternate route. EOF terminates the path, so newlines are harmless.
        let sent = self
            .writer
            .write_all(candidate.as_os_str().as_encoded_bytes());
        drop(self.writer);
        let outcome = self.handle.join().map_err(|_| {
            (
                OperationStatus::InternalError,
                "pour worker panicked".into(),
                None,
            )
        })?;
        if sent.is_err() && outcome.record.exit_code == Some(0) {
            return Err((
                OperationStatus::ChildProcessError,
                "pour worker did not accept candidate".into(),
                Some(outcome.record),
            ));
        }
        Ok((outcome, self.output))
    }
}
