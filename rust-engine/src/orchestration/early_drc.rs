//! Check the completed baseline while the other strategies are running.
//! Only the final winner goes through the normal publication path. A
//! mismatched name, board, refill policy or project requires a new check.
use super::*;

type Reject = (OperationStatus, String, Option<ChildProcessRecord>);
pub(super) struct Inputs {
    pub(super) name: OsString,
    pub(super) draft: Vec<u8>,
    pub(super) project: Option<Vec<u8>>,
}

impl Inputs {
    pub(super) fn matches(&self, name: &OsStr, draft: &[u8], project: Option<&[u8]>) -> bool {
        self.name == name && self.draft == draft && self.project.as_deref() == project
    }
}

// One earlier CLI run, either a verified final measurement or the
// baseline of a parallel search. Even a failed DRC belongs to its exact
// inputs. A matching failure terminates publication without a retry.
pub(super) struct Checked {
    pub(super) inputs: Inputs,
    pub(super) refill: bool,
    pub(super) detail: &'static str,
    pub(super) result: Result<Report, Reject>,
}

impl Checked {
    pub(super) fn matches(
        &self,
        name: &OsStr,
        draft: &[u8],
        project: Option<&[u8]>,
        refill: bool,
    ) -> bool {
        self.refill == refill && self.inputs.matches(name, draft, project)
    }
}

pub(super) struct Report {
    pub(super) reference: Option<SavedBeforeDrc>,
    pub(super) filled: Option<Vec<u8>>,
    pub(super) report: apply::DrcReport,
    pub(super) child: ChildProcessRecord,
}

type Worker<'s> = (
    std::sync::mpsc::Sender<()>,
    thread::ScopedJoinHandle<'s, Option<Checked>>,
);

#[derive(Default)]
pub(super) struct Pending<'s> {
    worker: OnceLock<Worker<'s>>,
    abandoned: Arc<AtomicBool>,
}

impl<'s> Pending<'s> {
    pub(super) fn start<'env>(
        &self,
        scope: &'s thread::Scope<'s, 'env>,
        run: impl FnOnce(&AtomicBool) -> Option<Checked> + Send + 's,
    ) {
        let cancel = Arc::clone(&self.abandoned);
        let (finished, pending) = std::sync::mpsc::channel();
        let child = thread::Builder::new().spawn_scoped(scope, move || {
            // Short gaps between arms rarely cover even the startup of
            // kicad-cli. Let the normal path check the winner in that case.
            if !matches!(
                pending.recv_timeout(Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                return None;
            }
            run(&cancel)
        });
        if let Ok(child) = child {
            let _ = self.worker.set((finished, child));
        }
    }

    pub(super) fn finish(self, won: bool) -> Result<Option<Checked>, (OperationStatus, String)> {
        let Some((finished, child)) = self.worker.into_inner() else {
            return Ok(None);
        };
        if !won {
            self.abandoned.store(true, Ordering::Release);
        }
        drop(finished);
        let check = child.join().map_err(|_| {
            (
                OperationStatus::InternalError,
                "early portfolio check panicked".to_string(),
            )
        })?;
        Ok(if won { check } else { None })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    config: &OperationConfig,
    admitted: &AdmittedInputs,
    stage: &Path,
    bytes: &[u8],
    plan: &crate::model::Output,
    reference_needed: bool,
    cancel: &AtomicBool,
    deadline: Instant,
    lease: Option<&std::process::ChildStdin>,
) -> Option<Checked> {
    if cancel.load(Ordering::Acquire) || check_cancel_or_deadline(deadline).is_err() {
        return None;
    }
    let limit = config.max_child_output_bytes;
    let writer = apply::CopperWriter::new(&admitted.source_bytes, bytes);
    let staged = writer.apply(plan).ok()?;
    let refill = export::detect_board_has_copper_zones(&admitted.source_bytes).ok()?
        || detect_board_has_teardrops(&admitted.source_bytes).ok()?;
    let inputs = Inputs {
        name: config.output.file_name()?.to_owned(),
        draft: staged.bytes,
        project: prepare_drc_pro_bytes(admitted.project_bytes.as_deref()).ok()?,
    };
    let dir = stage.join("portfolio-baseline");
    let after = dir.join("after");
    let board = after.join(&inputs.name);
    let project = inputs.project.as_deref();
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    fs::create_dir_all(&after).ok()?;
    write_file_create_new(&board, &inputs.draft, 0o644).ok()?;
    write_drc_sidecars(&board, project, None, None).ok()?;
    let run = || {
        run_kicad_cli_drc(
            &board,
            &after.join("after-drc.json"),
            refill,
            Some(cancel),
            deadline,
            limit,
            lease,
        )
    };
    let result = thread::scope(|s| {
        let reference = reference_needed.then(|| {
            s.spawn(|| {
                prepare_before_drc_in_dir(
                    &dir.join("before"),
                    admitted,
                    project,
                    refill,
                    Some(cancel),
                    deadline,
                    limit,
                    lease,
                )
            })
        });
        let after = run();
        let before = reference
            .map(|c| {
                c.join().map_err(|_| {
                    (
                        OperationStatus::InternalError,
                        "reference worker panicked".into(),
                        None,
                    )
                })?
            })
            .transpose()?;
        let (report, child) = after?;
        let filled = if refill {
            Some(
                read_bounded_regular(&board, MAX_CANDIDATE_BYTES, "refilled candidate board")
                    .map_err(|e| {
                        let (st, msg) = e.into_status();
                        (st, msg, Some(child.clone()))
                    })?,
            )
        } else {
            None
        };
        Ok(Report {
            reference: before,
            filled,
            report,
            child,
        })
    });
    Some(Checked {
        inputs,
        refill,
        detail: "used baseline DRC during portfolio search",
        result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejection() -> Checked {
        Checked {
            inputs: Inputs {
                name: "route.kicad_pcb".into(),
                draft: vec![1],
                project: None,
            },
            refill: false,
            detail: "test",
            result: Err((
                OperationStatus::ChildProcessError,
                "KiCad failed".into(),
                None,
            )),
        }
    }

    #[test]
    fn early_failure_follows_the_winning_draft_only() {
        thread::scope(|scope| {
            for won in [false, true] {
                let pending = Pending::default();
                let (started, waiting) = std::sync::mpsc::channel();
                pending.start(scope, move |_| {
                    started.send(()).unwrap();
                    Some(rejection())
                });
                waiting.recv_timeout(Duration::from_secs(10)).unwrap();
                let outcome = pending.finish(won).unwrap();
                if won {
                    let check = outcome.unwrap();
                    let name = OsStr::new("route.kicad_pcb");
                    assert!(check.matches(name, &[1], None, false));
                    assert!(!check.matches(name, &[1], None, true));
                    assert!(!check.matches(name, &[2], None, false));
                    assert!(!check.matches(name, &[1], Some(&[2]), false));
                    assert!(!check.matches(OsStr::new("other.kicad_pcb"), &[1], None, false));
                    assert!(matches!(
                        check.result,
                        Err((OperationStatus::ChildProcessError, _, _))
                    ));
                } else {
                    assert!(outcome.is_none());
                }
            }
        });
    }
}
