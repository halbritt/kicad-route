mod companions;
mod dangling;
mod early_drc;
mod exit_search;
mod legacy_fields;
mod lettering;
#[cfg(target_os = "linux")]
mod lifetime;
mod measured_refill;
use measured_refill::RefillMode;
mod neck;
mod neck_search;
mod outer_pads;
mod paired_exit;
mod rail;
mod rail_search;
mod refill;
mod residual;
mod shorten;
mod shove;
mod zone_cut;

#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn initialize_standalone_lifetimes(args: &[std::ffi::OsString]) -> Option<u8> {
    lifetime::initialize(args)
}

use crate::{
    identity::MAX_REQUEST_BYTES,
    kicad_format::{
        self, apply, export,
        sexpr::{self, parse_single_root, SexprNode},
        sidecars::{
            check_json_object_no_dup_keys, clear_drc_exclusions, equivalent_tables,
            parse_json_object_no_dup_keys, relocated_footprint_table,
        },
        FormatError,
    },
    model::{Input, Limits, Output, Rules, Status, RESULT_VERSION},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{hash_map::RandomState, BTreeMap, BTreeSet, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    hash::{BuildHasher, Hasher},
    io::{ErrorKind, Read, Write},
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::{
    fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    process::{CommandExt, ExitStatusExt},
};

pub const OPERATION_SCHEMA: &str = "kicad-route/native-operation/1";
pub const OPERATION_VERSION: u32 = 1;
pub const APPLY_REPORT_SCHEMA: &str = "kicad-route/native-apply-report/1";
pub const APPLY_REPORT_VERSION: u32 = 1;
pub const MAX_CANDIDATE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MAX_EXPANSIONS: u64 = 100_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MIN_TIMEOUT_MS: u64 = 1;
pub const MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const DEFAULT_MAX_CHILD_OUTPUT_BYTES: usize = 1_048_576;
pub const MIN_CHILD_OUTPUT_BYTES: usize = 1024;
pub const MAX_CHILD_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 4096;
const CHILD_KILL_GRACE_MS: u64 = 200;
const MAX_SYMLINK_HOPS: usize = 40;

static OP_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
mod unix_sys {
    use std::ffi::c_int;
    pub const SIGINT: c_int = 2;
    pub const SIGTERM: c_int = 15;
    pub const SIGKILL: c_int = 9;
    pub const SIG_IGN: usize = 1;
    pub const SIG_ERR: usize = usize::MAX;

    extern "C" {
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
        pub fn signal(sig: c_int, handler: usize) -> usize;
    }
}

#[cfg(unix)]
static CANCEL_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
static SIGNAL_STATE: Mutex<SignalInstallState> = Mutex::new(SignalInstallState {
    ref_count: 0,
    prev_sigint: None,
    prev_sigterm: None,
});

#[cfg(unix)]
struct SignalInstallState {
    ref_count: usize,
    prev_sigint: Option<usize>,
    prev_sigterm: Option<usize>,
}

#[cfg(unix)]
extern "C" fn handle_cancel_signal(sig: std::ffi::c_int) {
    CANCEL_SIGNAL.store(sig, Ordering::SeqCst);
}

#[cfg(all(unix, target_os = "linux"))]
fn is_signal_ignored_proc(sig: std::ffi::c_int) -> Option<bool> {
    if !(1..=64).contains(&sig) {
        return None;
    }
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let hex = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))?
        .trim();
    let mask = u64::from_str_radix(hex, 16).ok()?;
    Some((mask & (1u64 << (sig - 1))) != 0)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_signal_ignored_proc(_sig: std::ffi::c_int) -> Option<bool> {
    None
}

#[cfg(unix)]
unsafe fn install_cancel_handler(sig: std::ffi::c_int, handler: usize) -> Option<usize> {
    if is_signal_ignored_proc(sig) == Some(true) {
        return None;
    }
    let prev = unix_sys::signal(sig, handler);
    if prev == unix_sys::SIG_ERR {
        return None;
    }
    if prev == unix_sys::SIG_IGN {
        let _ = unix_sys::signal(sig, unix_sys::SIG_IGN);
        let _ = CANCEL_SIGNAL.compare_exchange(sig, 0, Ordering::SeqCst, Ordering::SeqCst);
        return None;
    }
    Some(prev)
}

#[cfg(unix)]
struct SignalGuard;

#[cfg(unix)]
impl SignalGuard {
    fn acquire() -> Self {
        let mut state = SIGNAL_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.ref_count == 0 {
            CANCEL_SIGNAL.store(0, Ordering::SeqCst);
            let h = handle_cancel_signal as *const () as usize;
            // SAFETY: installing a signal-safe atomic store handler; SIG_IGN and
            // SIG_ERR are never queued for restoration, and prior handlers are
            // restored on final Drop.
            unsafe {
                state.prev_sigint = install_cancel_handler(unix_sys::SIGINT, h);
                state.prev_sigterm = install_cancel_handler(unix_sys::SIGTERM, h);
            }
        }
        state.ref_count = state
            .ref_count
            .checked_add(1)
            .expect("SignalGuard ref_count overflow");
        Self
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        let mut state = SIGNAL_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.ref_count > 0 {
            state.ref_count -= 1;
            if state.ref_count == 0 {
                // SAFETY: restoring previously saved signal dispositions (excluding SIG_IGN/SIG_ERR).
                unsafe {
                    if let Some(prev) = state.prev_sigint.take() {
                        let _ = unix_sys::signal(unix_sys::SIGINT, prev);
                    }
                    if let Some(prev) = state.prev_sigterm.take() {
                        let _ = unix_sys::signal(unix_sys::SIGTERM, prev);
                    }
                }
                CANCEL_SIGNAL.store(0, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(not(unix))]
struct SignalGuard;
#[cfg(not(unix))]
impl SignalGuard {
    fn acquire() -> Self {
        Self
    }
}

fn cancellation_signal() -> Option<i32> {
    #[cfg(unix)]
    {
        let sig = CANCEL_SIGNAL.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Complete,
    Invalid,
    Unsupported,
    NativeValidationFailed,
    Unroutable,
    BudgetExhausted,
    WorkExhausted,
    AdmissionExceeded,
    JournalExhausted,
    NestingExhausted,
    OperationTimeout,
    Cancelled,
    ChildOutputExceeded,
    InternalError,
    ChildProcessError,
    UsageRefused,
    PublicationRefused,
    DestinationExists,
    AmbiguousTermination,
}

impl OperationStatus {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Complete => 0,
            Self::Invalid | Self::Unsupported | Self::NativeValidationFailed => 2,
            Self::Unroutable => 3,
            Self::BudgetExhausted => 4,
            Self::WorkExhausted => 5,
            Self::AdmissionExceeded
            | Self::JournalExhausted
            | Self::NestingExhausted
            | Self::OperationTimeout
            | Self::Cancelled
            | Self::ChildOutputExceeded => 6,
            Self::InternalError | Self::ChildProcessError => 7,
            Self::UsageRefused
            | Self::PublicationRefused
            | Self::DestinationExists
            | Self::AmbiguousTermination => 8,
        }
    }
}

const STOCK_NATIVE_BRIDGE_BYTES: &[u8] = include_bytes!("../../tools/rust_engine_kicad.py");

fn stock_bridge_sha256() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| sha256_hex(STOCK_NATIVE_BRIDGE_BYTES))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BridgeMode {
    #[default]
    Auto,
    Rust,
    Python,
}

#[derive(Clone, Debug)]
pub struct OperationConfig {
    pub source: PathBuf,
    pub output: PathBuf,
    pub rules: Option<PathBuf>,
    pub project: Option<PathBuf>,
    pub limits: Option<PathBuf>,
    pub max_expansions: u64,
    pub operation_result: Option<PathBuf>,
    pub save_request: Option<PathBuf>,
    pub native_bridge: Option<PathBuf>,
    pub python: PathBuf,
    pub timeout_ms: u64,
    pub max_child_output_bytes: usize,
    pub pour_area_loss: Option<f64>,
    pub pour_min_spokes: Option<u32>,
    pub threads: usize,
    pub bridge_mode: BridgeMode,
    pub routing_options: crate::model::RoutingOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BinaryIdentity {
    pub name: String,
    pub crate_version: String,
    pub binary_sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SidecarCheck {
    pub checked_original_path: bool,
    pub checked_canonical_path: bool,
    pub kicad_pro_present: bool,
    pub kicad_dru_present: bool,
    pub passed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceRecord {
    pub original_path: String,
    pub canonical_path: Option<String>,
    pub source_sha256: Option<String>,
    pub source_bytes: Option<u64>,
    pub sidecar_check: SidecarCheck,
    pub snapshot_sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestRecord {
    pub rules_path: Option<String>,
    pub rules_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dru_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dru_sha256: Option<String>,
    pub limits_path: Option<String>,
    pub limits_sha256: Option<String>,
    pub max_expansions: u64,
    pub request_sha256: Option<String>,
    pub request_bytes: Option<u64>,
    pub saved_request_path: Option<String>,
    pub request_json: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BudgetsRecord {
    pub work_limits: Option<Limits>,
    pub max_expansions: u64,
    pub operation_timeout_ms: u64,
    pub child_output_limit_bytes: usize,
    pub wall_elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildProcessRecord {
    pub program: String,
    pub argv: Vec<String>,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stderr_tail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhaseRecord {
    pub phase: String,
    pub status: String,
    pub elapsed_ms: u64,
    pub detail: Option<String>,
    pub child: Option<ChildProcessRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingSummary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_pairs: Vec<crate::model::RoutedPair>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bus_groups: Vec<Vec<u32>>,
    pub result_version: u32,
    pub status: String,
    pub expanded_states: u64,
    pub work_used: u64,
    pub added_track_count: usize,
    #[serde(default)]
    pub added_via_count: usize,
    pub removed_track_count: usize,
    pub request_sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StagingRecord {
    pub dir: Option<String>,
    pub cleaned_up: bool,
    pub cleanup_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublicationRecord {
    pub destination_path: String,
    pub commit_point_reached: bool,
    pub published: bool,
    pub output_sha256: Option<String>,
    pub output_bytes: Option<u64>,
    pub ambiguous_termination: bool,
    pub reconciliation_note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OperationResult {
    pub schema: String,
    pub version: u32,
    pub operation_id: String,
    pub binary: BinaryIdentity,
    pub status: OperationStatus,
    pub exit_code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub source: SourceRecord,
    pub request: RequestRecord,
    pub budgets: BudgetsRecord,
    pub phases: Vec<PhaseRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_fallback_reason: Option<String>,
    #[serde(default)]
    pub threads_used: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winning_arm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingSummary>,
    pub staging: StagingRecord,
    pub publication: PublicationRecord,
    #[serde(skip)]
    operation_result_admitted: bool,
}

#[derive(Debug, Deserialize)]
struct ApplyValidationReport {
    schema: String,
    version: u32,
    source_id: String,
    request_sha256: String,
    candidate_sha256: String,
    candidate_bytes: u64,
    #[serde(default)]
    before_unconnected_count: Option<u64>,
    after_unconnected_count: u64,
    introduced_violation_count: u64,
    added_track_count: usize,
    #[serde(default)]
    added_via_count: usize,
    #[serde(default)]
    has_copper_zones: bool,
    #[serde(default)]
    pour_integrity_checked: bool,
    #[serde(default)]
    pour_integrity_passed: bool,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn generate_operation_id() -> String {
    let seq = OP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut entropy = [0u8; 16];
    let got_urandom = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut entropy))
        .is_ok();
    if !got_urandom {
        let s1 = RandomState::new().build_hasher().finish().to_le_bytes();
        let s2 = RandomState::new().build_hasher().finish().to_le_bytes();
        entropy[..8].copy_from_slice(&s1);
        entropy[8..].copy_from_slice(&s2);
    }
    let mut hasher = Sha256::new();
    hasher.update(b"kicad-route-op-id");
    hasher.update(entropy);
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{}-{seq}", &digest[..32])
}

fn compute_binary_identity() -> BinaryIdentity {
    static BINARY_IDENTITY: OnceLock<BinaryIdentity> = OnceLock::new();
    BINARY_IDENTITY
        .get_or_init(|| {
            let binary_sha256 = std::env::current_exe().ok().and_then(|exe| {
                let mut file = File::open(exe).ok()?;
                let mut hasher = Sha256::new();
                let mut buf = [0u8; 65536];
                loop {
                    let n = file.read(&mut buf).ok()?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                Some(
                    hasher
                        .finalize()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect(),
                )
            });
            BinaryIdentity {
                name: "kicad-route-engine".to_owned(),
                crate_version: env!("CARGO_PKG_VERSION").to_owned(),
                binary_sha256,
            }
        })
        .clone()
}

struct OwnedTempDir {
    path: Option<PathBuf>,
    publication: Option<companions::Publication>,
    #[cfg(target_os = "linux")]
    inode: Option<File>,
    #[cfg(target_os = "linux")]
    keeper: Option<Child>,
}

impl OwnedTempDir {
    fn create_in(parent: &Path, prefix: &str, op_id: &str) -> std::io::Result<Self> {
        #[cfg(target_os = "linux")]
        if lifetime::enabled() {
            return lifetime::create_directory(parent, prefix, op_id, None);
        }
        Self::create_local(parent, prefix, op_id)
    }
    fn for_board(
        output: &Path,
        op_id: &str,
        deadline: Instant,
    ) -> Result<Self, (OperationStatus, String)> {
        let publication = companions::Publication::lock(output, deadline)?;
        let parent = parent_dir_or_dot(output);
        let prefix = ".kicad-route-pub-";
        let error = |e: std::io::Error| {
            (
                OperationStatus::PublicationRefused,
                format!("cannot stage board publication: {e}"),
            )
        };
        #[cfg(target_os = "linux")]
        if lifetime::enabled() {
            return lifetime::create_directory(parent, prefix, op_id, Some(publication))
                .map_err(error);
        }
        let mut stage = Self::create_local(parent, prefix, op_id).map_err(error)?;
        stage.publication = Some(publication);
        Ok(stage)
    }
    fn create_local(parent: &Path, prefix: &str, op_id: &str) -> std::io::Result<Self> {
        for attempt in 0..64u32 {
            let name = if attempt == 0 {
                format!("{prefix}{op_id}")
            } else {
                format!("{prefix}{op_id}-{attempt}")
            };
            let candidate = parent.join(name);
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => {
                    return Ok(Self {
                        publication: None,
                        #[cfg(target_os = "linux")]
                        inode: Some(File::open(&candidate).inspect_err(|_| {
                            let _ = fs::remove_dir(&candidate);
                        })?),
                        #[cfg(target_os = "linux")]
                        keeper: None,
                        path: Some(candidate),
                    })
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            "exhausted unique staging directory attempts",
        ))
    }

    fn native_lease(&self) -> Option<&std::process::ChildStdin> {
        #[cfg(target_os = "linux")]
        {
            self.keeper.as_ref()?.stdin.as_ref()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if let Some(dir) = self.path.take() {
            #[cfg(target_os = "linux")]
            {
                if let Some(mut keeper) = self.keeper.take() {
                    drop(keeper.stdin.take());
                    if keeper.wait().is_ok_and(|s| s.success()) {
                        return Ok(());
                    }
                }
            }
            if let Some(board) = &self.publication {
                #[cfg(target_os = "linux")]
                let stage = {
                    use std::os::fd::AsRawFd;
                    let inode = self
                        .inode
                        .as_ref()
                        .ok_or("missing publication staging directory")?;
                    PathBuf::from(format!("/proc/self/fd/{}", inode.as_raw_fd()))
                };
                #[cfg(not(target_os = "linux"))]
                let stage = dir.clone();
                board
                    .rollback_unlinked_board(&stage)
                    .map_err(|e| format!("cannot clean up publication companions: {e}"))?;
            }
            #[cfg(target_os = "linux")]
            {
                if let Some(inode) = self.inode.take() {
                    return lifetime::remove_owned(&dir, &inode)
                        .map_err(|e| format!("failed to clean up {}: {e}", dir.display()));
                }
            }
            match fs::remove_dir_all(&dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("failed to clean up {}: {e}", dir.display())),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        if let Err(e) = self.cleanup() {
            write_stderr_line(&format!("native staging cleanup: {e}"));
        }
    }
}

fn write_file_create_new(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(mode);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = opts.open(path)?;
    let write_res = (|| {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(path);
    }
    write_res
}

fn parent_dir_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// The destination link is already visible. Any subsequent error must keep
/// that fact in the caller's result and leave the linked file in place.
fn sync_published_directory(destination: &Path) -> std::io::Result<()> {
    let parent = parent_dir_or_dot(destination);
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!(
                    "{} was linked, but syncing its directory {} failed: {e}",
                    destination.display(),
                    parent.display()
                ),
            )
        })
}

fn atomic_hard_link_publish(
    destination: &Path,
    bytes: &[u8],
    op_id: &str,
    mode: u32,
    on_link: impl FnOnce(),
) -> std::io::Result<()> {
    let parent = parent_dir_or_dot(destination);
    let mut pub_dir = OwnedTempDir::create_in(parent, ".kicad-route-pub-", op_id)?;
    let name = destination
        .file_name()
        .ok_or_else(|| std::io::Error::other("destination needs a file name"))?;
    let candidate = pub_dir
        .path()
        .ok_or_else(|| std::io::Error::other("missing publication staging dir"))?
        .join(name);
    write_file_create_new(&candidate, bytes, mode)?;
    fs::hard_link(&candidate, destination)?;
    on_link();
    sync_published_directory(destination)?;
    let _ = pub_dir.cleanup();
    Ok(())
}

fn normalized_parent_filename(path: &Path) -> Option<(PathBuf, OsString)> {
    let name = path.file_name()?.to_os_string();
    let parent = parent_dir_or_dot(path);
    let canon_parent = fs::canonicalize(parent).ok()?;
    Some((canon_parent, name))
}

fn paths_may_alias(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    if let (Some(ka), Some(kb)) = (normalized_parent_filename(a), normalized_parent_filename(b)) {
        if ka == kb {
            return true;
        }
    }
    false
}

fn resolve_native_bridge(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        let meta = fs::metadata(p)
            .map_err(|e| format!("cannot inspect --native-bridge {}: {e}", p.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "--native-bridge is not a regular file: {}",
                p.display()
            ));
        }
        return Ok(p.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1) {
            let candidate = anc.join("tools/rust_engine_kicad.py");
            if fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
                return Ok(candidate);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors() {
            let candidate = anc.join("tools/rust_engine_kicad.py");
            if fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
                return Ok(candidate);
            }
        }
    }
    let manifest_fallback =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/rust_engine_kicad.py");
    if fs::metadata(&manifest_fallback).is_ok_and(|m| m.is_file()) {
        return Ok(manifest_fallback);
    }
    Err("cannot locate tools/rust_engine_kicad.py; pass --native-bridge".to_owned())
}

fn is_canonical_board_alias(path: &Path, canonical: Option<&Path>) -> bool {
    let Some(canon) = canonical else {
        return false;
    };
    if path == canon {
        return true;
    }
    if path.file_name() != canon.file_name() {
        return false;
    }
    let parent = parent_dir_or_dot(path);
    fs::canonicalize(parent).ok().as_deref() == canon.parent()
}

fn check_sidecar_at(
    path: &Path,
    canonical: Option<&Path>,
    check: &mut SidecarCheck,
) -> Result<(), (OperationStatus, String)> {
    if path.file_name().is_none() {
        return Ok(());
    }
    let is_canon = is_canonical_board_alias(path, canonical);
    // A renamed alias in the same directory uses the same directory-wide
    // library table. An alias in another project can shadow that context.
    let directory = parent_dir_or_dot(path);
    if canonical.and_then(Path::parent) != fs::canonicalize(directory).ok().as_deref() {
        let table = directory.join("fp-lib-table");
        match fs::symlink_metadata(&table) {
            Ok(_) => {
                return Err((
                    OperationStatus::Unsupported,
                    format!(
                        "ambiguous symlink-hop fp-lib-table shadows canonical board: {}",
                        table.display()
                    ),
                ))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => {
                return Err((
                    OperationStatus::Invalid,
                    format!("cannot inspect {}: {e}", table.display()),
                ))
            }
        }
    }
    for (ext, flag) in [
        ("kicad_pro", &mut check.kicad_pro_present),
        ("kicad_dru", &mut check.kicad_dru_present),
    ] {
        let sidecar = path.with_extension(ext);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => {
                *flag = true;
                if !is_canon {
                    return Err((
                        OperationStatus::Unsupported,
                        format!(
                            "ambiguous symlink-hop .{ext} sidecar shadows canonical board: {}",
                            sidecar.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err((
                    OperationStatus::Invalid,
                    format!("cannot inspect sidecar {}: {e}", sidecar.display()),
                ));
            }
        }
    }
    Ok(())
}

fn check_source_sidecars(
    original: &Path,
    canonical: Option<&Path>,
) -> (SidecarCheck, Result<(), (OperationStatus, String)>) {
    let mut check = SidecarCheck {
        checked_original_path: true,
        checked_canonical_path: false,
        kicad_pro_present: false,
        kicad_dru_present: false,
        passed: false,
    };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut cur = original.to_path_buf();

    for hop in 0..=MAX_SYMLINK_HOPS {
        if seen.insert(cur.clone()) {
            if let Err(err) = check_sidecar_at(&cur, canonical, &mut check) {
                return (check, Err(err));
            }
        }
        let parent = parent_dir_or_dot(&cur);
        let canon_parent = fs::canonicalize(parent).ok();
        if let (Some(name), Some(cp)) = (cur.file_name(), canon_parent.as_ref()) {
            let norm_cur = cp.join(name);
            if seen.insert(norm_cur.clone()) {
                if let Err(err) = check_sidecar_at(&norm_cur, canonical, &mut check) {
                    return (check, Err(err));
                }
            }
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if hop >= MAX_SYMLINK_HOPS {
                    return (
                        check,
                        Err((
                            OperationStatus::Invalid,
                            format!(
                                "too many symbolic link levels resolving source {}",
                                original.display()
                            ),
                        )),
                    );
                }
                let target = match fs::read_link(&cur) {
                    Ok(t) => t,
                    Err(e) => {
                        return (
                            check,
                            Err((
                                OperationStatus::Invalid,
                                format!("cannot read symlink {}: {e}", cur.display()),
                            )),
                        );
                    }
                };
                cur = if target.is_absolute() {
                    target
                } else {
                    canon_parent
                        .unwrap_or_else(|| parent.to_path_buf())
                        .join(target)
                };
            }
            Ok(_) => break,
            Err(e) => {
                return (
                    check,
                    Err((
                        OperationStatus::Invalid,
                        format!("cannot inspect source {}: {e}", cur.display()),
                    )),
                );
            }
        }
    }

    if let Some(canon) = canonical {
        check.checked_canonical_path = true;
        if seen.insert(canon.to_path_buf()) {
            if let Err(err) = check_sidecar_at(canon, canonical, &mut check) {
                return (check, Err(err));
            }
        }
    }
    check.passed = true;
    (check, Ok(()))
}

enum BoundedReadError {
    NotRegular(String),
    Io(String),
    TooLarge(String),
}

impl BoundedReadError {
    fn into_status(self) -> (OperationStatus, String) {
        match self {
            Self::NotRegular(m) | Self::Io(m) => (OperationStatus::Invalid, m),
            Self::TooLarge(m) => (OperationStatus::AdmissionExceeded, m),
        }
    }
}

fn read_bounded_regular_with_meta(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<(Vec<u8>, fs::Metadata), BoundedReadError> {
    let pre_meta = fs::metadata(path).map_err(|e| {
        BoundedReadError::Io(format!("cannot stat {label} {}: {e}", path.display()))
    })?;
    if !pre_meta.is_file() {
        return Err(BoundedReadError::NotRegular(format!(
            "{label} is not a regular file: {}",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    options.custom_flags(libc::O_NONBLOCK); // A FIFO replacing the file must not stall admission.
    let file = options.open(path).map_err(|e| {
        BoundedReadError::Io(format!("cannot open {label} {}: {e}", path.display()))
    })?;
    let open_meta = file.metadata().map_err(|e| {
        BoundedReadError::Io(format!("cannot inspect {label} {}: {e}", path.display()))
    })?;
    if !open_meta.is_file() {
        return Err(BoundedReadError::NotRegular(format!(
            "{label} is not a regular file: {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            BoundedReadError::Io(format!("cannot read {label} {}: {e}", path.display()))
        })?;
    if bytes.len() > max_bytes {
        return Err(BoundedReadError::TooLarge(format!(
            "{label} exceeds {max_bytes} bytes: {}",
            path.display()
        )));
    }
    Ok((bytes, open_meta))
}

fn read_bounded_regular(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, BoundedReadError> {
    read_bounded_regular_with_meta(path, max_bytes, label).map(|(bytes, _)| bytes)
}

fn verify_regular_non_symlink(path: &Path, label: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("missing {label} {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "{label} is not a regular non-symlink file: {}",
            path.display()
        ));
    }
    Ok(())
}

struct PipeCapture {
    bytes: Vec<u8>,
    total_bytes: u64,
    truncated: bool,
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    limit: usize,
    overflow: Arc<AtomicBool>,
    done: std::sync::mpsc::Sender<()>,
) -> thread::JoinHandle<PipeCapture> {
    thread::spawn(move || {
        let mut capture = PipeCapture {
            bytes: Vec::new(),
            total_bytes: 0,
            truncated: false,
        };
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    capture.total_bytes = capture.total_bytes.saturating_add(n as u64);
                    if capture.total_bytes > limit as u64 {
                        let remaining = limit.saturating_sub(capture.bytes.len());
                        if remaining > 0 {
                            capture.bytes.extend_from_slice(&buf[..remaining]);
                        }
                        capture.truncated = true;
                        overflow.store(true, Ordering::Release);
                        break;
                    }
                    capture.bytes.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = done.send(());
        capture
    })
}

struct ChildGroupGuard {
    child: Option<Child>,
    pgid: i32,
}

impl ChildGroupGuard {
    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            if self.pgid > 0 {
                #[cfg(unix)]
                unsafe {
                    let _ = unix_sys::kill(-self.pgid, unix_sys::SIGKILL);
                }
            }
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn send_pgid_signal(pgid: i32, sig: i32) {
    if pgid > 0 {
        #[cfg(unix)]
        unsafe {
            let _ = unix_sys::kill(-pgid, sig);
        }
        #[cfg(not(unix))]
        let _ = sig;
    }
}

fn format_stderr_tail(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let slice = if bytes.len() > STDERR_TAIL_BYTES {
        &bytes[bytes.len() - STDERR_TAIL_BYTES..]
    } else {
        bytes
    };
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn has_console_error(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(bytes);
    for raw_line in text.lines() {
        let mut s = raw_line.trim_start();
        let b = s.as_bytes();
        if b.len() >= 9
            && b[0].is_ascii_digit()
            && b[1].is_ascii_digit()
            && b[2] == b':'
            && b[3].is_ascii_digit()
            && b[4].is_ascii_digit()
            && b[5] == b':'
            && b[6].is_ascii_digit()
            && b[7].is_ascii_digit()
            && b[8] == b':'
        {
            s = s[9..].trim_start();
        }
        if s.len() >= 5 && s[..5].eq_ignore_ascii_case("fatal") {
            let after_fatal = &s[5..];
            if after_fatal.starts_with(char::is_whitespace) {
                s = after_fatal.trim_start();
            }
        }
        if s.len() >= 5 && s[..5].eq_ignore_ascii_case("error") {
            let rest = &s[5..];
            if rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    false
}

struct ChildRunOutcome {
    record: ChildProcessRecord,
    spawn_error: Option<String>,
    output_exceeded: bool,
    console_error: bool,
    console_tail: Option<String>,
}

impl ChildRunOutcome {
    fn succeeded(&self) -> bool {
        self.spawn_error.is_none()
            && !self.record.timed_out
            && !self.record.cancelled
            && !self.output_exceeded
            && self.record.signal.is_none()
            && self.record.exit_code == Some(0)
    }
}

fn run_bounded_child(
    program: &Path,
    args: &[OsString],
    deadline: Instant,
    max_output_bytes: usize,
    stage_lease: Option<&std::process::ChildStdin>,
) -> ChildRunOutcome {
    run_bounded_child_with_env(
        program,
        args,
        deadline,
        max_output_bytes,
        stage_lease,
        &[],
        Stdio::null(),
        None,
    )
}

fn run_bounded_child_with_env(
    program: &Path,
    args: &[OsString],
    deadline: Instant,
    max_output_bytes: usize,
    _stage_lease: Option<&std::process::ChildStdin>,
    extra_env: &[(&str, &Path)],
    stdin: Stdio,
    abandoned: Option<&AtomicBool>,
) -> ChildRunOutcome {
    let argv: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    #[cfg(target_os = "linux")]
    let mut group = None;
    let spawn = (|| {
        #[cfg(target_os = "linux")]
        if lifetime::enabled() {
            group = Some(lifetime::NativeGroup::new(_stage_lease)?);
        }
        #[cfg(target_os = "linux")]
        cmd.process_group(group.as_ref().map_or(0, |g| g.id));
        #[cfg(all(unix, not(target_os = "linux")))]
        cmd.process_group(0);
        cmd.spawn()
    })();
    let mut child = match spawn {
        Ok(c) => c,
        Err(e) => {
            return ChildRunOutcome {
                record: ChildProcessRecord {
                    program: program.display().to_string(),
                    argv,
                    pid: None,
                    exit_code: None,
                    signal: None,
                    timed_out: false,
                    cancelled: false,
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stderr_tail: None,
                },
                spawn_error: Some(format!("failed to spawn {}: {e}", program.display())),
                output_exceeded: false,
                console_error: false,
                console_tail: None,
            };
        }
    };

    let pid = child.id();
    let pgid = i32::try_from(pid).unwrap_or(0);
    #[cfg(target_os = "linux")]
    let pgid = group.as_ref().map_or(pgid, |g| g.id);
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let overflow = Arc::new(AtomicBool::new(false));
    let (done, readers_done) = std::sync::mpsc::channel();
    #[cfg(target_os = "linux")]
    let exit = lifetime::ChildExit::new(pid);
    #[cfg(target_os = "linux")]
    let wait = || exit.wait();
    #[cfg(not(target_os = "linux"))]
    let wait = || thread::sleep(Duration::from_millis(10));
    let out_handle = spawn_pipe_reader(
        stdout,
        max_output_bytes,
        Arc::clone(&overflow),
        done.clone(),
    );
    let err_handle = spawn_pipe_reader(stderr, max_output_bytes, Arc::clone(&overflow), done);

    let mut guard = ChildGroupGuard {
        child: Some(child),
        pgid,
    };

    let mut timed_out = false;
    let mut cancelled = false;
    let mut output_exceeded = false;
    let mut exit_status = None;

    loop {
        if let Some(ch) = guard.child.as_mut() {
            match ch.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    guard.child = None;
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if overflow.load(Ordering::Acquire) {
            output_exceeded = true;
            break;
        }
        if cancellation_signal().is_some()
            || abandoned.is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            cancelled = true;
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        wait();
    }

    if output_exceeded || cancelled || timed_out {
        #[cfg(unix)]
        send_pgid_signal(pgid, unix_sys::SIGTERM);
        let grace_end = Instant::now() + Duration::from_millis(CHILD_KILL_GRACE_MS);
        let mut reaped = false;
        while Instant::now() < grace_end {
            if let Some(ch) = guard.child.as_mut() {
                if let Ok(Some(status)) = ch.try_wait() {
                    exit_status = Some(status);
                    guard.child = None;
                    reaped = true;
                    break;
                }
            }
            wait();
        }
        if !reaped {
            #[cfg(unix)]
            send_pgid_signal(pgid, unix_sys::SIGKILL);
            if let Some(mut ch) = guard.child.take() {
                exit_status = ch.wait().ok();
            }
        } else if readers_done.try_iter().count() < 2 {
            // A grandchild may have survived and kept pipes open after leader exit.
            #[cfg(unix)]
            send_pgid_signal(pgid, unix_sys::SIGKILL);
        }
    } else {
        let pipe_wait = Instant::now() + Duration::from_millis(50);
        // Limit the total wait for both pipes, including descendants
        // that may have inherited a writer after the child exited.
        if (0..2).any(|_| {
            readers_done
                .recv_timeout(pipe_wait.saturating_duration_since(Instant::now()))
                .is_err()
        }) {
            #[cfg(unix)]
            send_pgid_signal(pgid, unix_sys::SIGKILL);
        }
    }

    let out_cap = out_handle.join().unwrap_or(PipeCapture {
        bytes: Vec::new(),
        total_bytes: 0,
        truncated: false,
    });
    let err_cap = err_handle.join().unwrap_or(PipeCapture {
        bytes: Vec::new(),
        total_bytes: 0,
        truncated: false,
    });

    let exit_code = exit_status.and_then(|s| s.code());
    #[cfg(unix)]
    let signal = exit_status.and_then(|s| s.signal());
    #[cfg(not(unix))]
    let signal = None;

    let truncated_any = out_cap.truncated || err_cap.truncated;
    if truncated_any {
        output_exceeded = true;
    }

    let console_error = has_console_error(&out_cap.bytes) || has_console_error(&err_cap.bytes);
    let console_tail = if console_error {
        let mut combined = Vec::new();
        if !out_cap.bytes.is_empty() {
            combined.extend_from_slice(&out_cap.bytes);
            combined.push(b'\n');
        }
        combined.extend_from_slice(&err_cap.bytes);
        format_stderr_tail(&combined)
    } else {
        None
    };

    ChildRunOutcome {
        record: ChildProcessRecord {
            program: program.display().to_string(),
            argv,
            pid: Some(pid),
            exit_code,
            signal,
            timed_out,
            cancelled,
            stdout_bytes: out_cap.total_bytes,
            stderr_bytes: err_cap.total_bytes,
            stdout_truncated: out_cap.truncated,
            stderr_truncated: err_cap.truncated,
            stderr_tail: format_stderr_tail(&err_cap.bytes),
        },
        spawn_error: None,
        output_exceeded,
        console_error,
        console_tail,
    }
}

#[derive(Deserialize)]
struct PythonStderrError {
    status: String,
    reason: String,
}

fn parse_child_failure(outcome: &ChildRunOutcome, phase_name: &str) -> (OperationStatus, String) {
    if let Some(err) = &outcome.spawn_error {
        return (OperationStatus::ChildProcessError, err.clone());
    }
    if outcome.record.cancelled {
        return (
            OperationStatus::Cancelled,
            format!("{phase_name} cancelled by signal"),
        );
    }
    if outcome.record.timed_out {
        return (
            OperationStatus::OperationTimeout,
            format!("{phase_name} exceeded operation wall-clock timeout"),
        );
    }
    if outcome.output_exceeded {
        return (
            OperationStatus::ChildOutputExceeded,
            format!("{phase_name} child output exceeded byte cap"),
        );
    }
    if let Some(sig) = outcome.record.signal {
        return (
            OperationStatus::ChildProcessError,
            format!("{phase_name} child terminated by signal {sig}"),
        );
    }
    if let Some(tail) = &outcome.record.stderr_tail {
        for line in tail.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<PythonStderrError>(trimmed) {
                let status = match parsed.status.as_str() {
                    "unsupported" => OperationStatus::Unsupported,
                    "invalid" => OperationStatus::Invalid,
                    "native_validation_failed" => OperationStatus::NativeValidationFailed,
                    "output_exists" => OperationStatus::DestinationExists,
                    _ => OperationStatus::ChildProcessError,
                };
                return (status, parsed.reason);
            }
            break;
        }
    }
    (
        OperationStatus::ChildProcessError,
        format!(
            "{phase_name} exited with code {:?}{}",
            outcome.record.exit_code,
            outcome
                .record
                .stderr_tail
                .as_deref()
                .map(|t| format!(": {}", t.trim()))
                .unwrap_or_default()
        ),
    )
}

fn map_routing_status(status: Status) -> OperationStatus {
    match status {
        Status::Complete => OperationStatus::Complete,
        Status::Unsupported => OperationStatus::Unsupported,
        Status::Invalid => OperationStatus::Invalid,
        Status::Unroutable => OperationStatus::Unroutable,
        Status::BudgetExhausted => OperationStatus::BudgetExhausted,
        Status::WorkExhausted => OperationStatus::WorkExhausted,
        Status::OperationTimeout => OperationStatus::OperationTimeout,
        Status::Cancelled => OperationStatus::Cancelled,
        Status::AdmissionExceeded => OperationStatus::AdmissionExceeded,
        Status::JournalExhausted => OperationStatus::JournalExhausted,
        Status::NestingExhausted => OperationStatus::NestingExhausted,
        Status::InternalError => OperationStatus::InternalError,
    }
}

#[derive(Default)]
struct CommitHooks<'a> {
    before_commit: Option<Box<dyn FnOnce() + 'a>>,
    after_commit: Option<Box<dyn FnOnce() + 'a>>,
}

fn finish_result(
    result: &mut OperationResult,
    status: OperationStatus,
    reason: Option<String>,
    start: Instant,
) {
    result.status = status;
    result.exit_code = status.exit_code();
    result.reason = reason;
    result.budgets.wall_elapsed_ms = start.elapsed().as_millis() as u64;
}

pub fn run_native(config: &OperationConfig) -> OperationResult {
    run_native_with_hooks(config, None)
}

fn run_native_with_hooks(
    config: &OperationConfig,
    hooks: Option<CommitHooks<'_>>,
) -> OperationResult {
    let binary = compute_binary_identity();
    let op_id = generate_operation_id();
    let _signal_guard = SignalGuard::acquire();
    let start = Instant::now();

    let mut result = OperationResult {
        schema: OPERATION_SCHEMA.to_owned(),
        version: OPERATION_VERSION,
        operation_id: op_id.clone(),
        binary,
        status: OperationStatus::InternalError,
        exit_code: OperationStatus::InternalError.exit_code(),
        reason: None,
        source: SourceRecord {
            original_path: config.source.display().to_string(),
            canonical_path: None,
            source_sha256: None,
            source_bytes: None,
            sidecar_check: SidecarCheck::default(),
            snapshot_sha256: None,
        },
        request: RequestRecord {
            rules_path: config.rules.as_ref().map(|p| p.display().to_string()),
            rules_sha256: None,
            project_path: config.project.as_ref().map(|p| p.display().to_string()),
            project_sha256: None,
            dru_path: None,
            dru_sha256: None,
            limits_path: config.limits.as_ref().map(|p| p.display().to_string()),
            limits_sha256: None,
            max_expansions: config.max_expansions,
            request_sha256: None,
            request_bytes: None,
            saved_request_path: None,
            request_json: None,
        },
        budgets: BudgetsRecord {
            work_limits: None,
            max_expansions: config.max_expansions,
            operation_timeout_ms: config.timeout_ms,
            child_output_limit_bytes: config.max_child_output_bytes,
            wall_elapsed_ms: 0,
        },
        phases: Vec::new(),
        export_backend: None,
        apply_backend: None,
        export_fallback_reason: None,
        apply_fallback_reason: None,
        threads_used: 0,
        winning_arm: None,
        routing: None,
        staging: StagingRecord {
            dir: None,
            cleaned_up: true,
            cleanup_error: None,
        },
        publication: PublicationRecord {
            destination_path: config.output.display().to_string(),
            commit_point_reached: false,
            published: false,
            output_sha256: None,
            output_bytes: None,
            ambiguous_termination: false,
            reconciliation_note: None,
        },
        operation_result_admitted: false,
    };

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        execute_phases(config, &op_id, start, &mut result, hooks)
    }));

    match outcome {
        Ok(Ok(())) => {
            finish_result(&mut result, OperationStatus::Complete, None, start);
        }
        Ok(Err((status, reason))) => {
            finish_result(&mut result, status, Some(reason), start);
        }
        Err(_) => {
            if let Some(dir) = result.staging.dir.as_deref() {
                let p = Path::new(dir);
                if p.exists() {
                    if let Err(e) = fs::remove_dir_all(p) {
                        result.staging.cleaned_up = false;
                        result.staging.cleanup_error = Some(e.to_string());
                    } else {
                        result.staging.cleaned_up = true;
                    }
                } else {
                    result.staging.cleaned_up = true;
                }
            }
            if result.publication.commit_point_reached {
                result.publication.ambiguous_termination = true;
                result.publication.reconciliation_note = Some(
                    "panic occurred at or after publication commit point; destination preserved and must be reconciled"
                        .to_owned(),
                );
                finish_result(
                    &mut result,
                    OperationStatus::AmbiguousTermination,
                    Some("internal panic at or after publication commit point".to_owned()),
                    start,
                );
            } else {
                finish_result(
                    &mut result,
                    OperationStatus::InternalError,
                    Some(
                        "internal panic before publication commit point; staging cleaned"
                            .to_owned(),
                    ),
                    start,
                );
            }
        }
    }

    result
}

#[derive(Debug)]
struct AdmittedSource {
    source_path: PathBuf,
    source_bytes: Vec<u8>,
    source_sha256: String,
    project_bytes: Option<Vec<u8>>,
    project_sha256: Option<String>,
    project_canonical: Option<PathBuf>,
    dru_bytes: Option<Vec<u8>>,
    footprint_table: Option<Vec<u8>>,
    dru_sha256: Option<String>,
}

struct AdmittedInputs {
    bridge_path: PathBuf,
    bridge_is_stock: bool,
    source_path: PathBuf,
    source_bytes: Vec<u8>,
    source_sha256: String,
    rules_bytes: Option<Vec<u8>>,
    project_bytes: Option<Vec<u8>>,
    dru_bytes: Option<Vec<u8>>,
    footprint_table: Option<Vec<u8>>,
    destination_companions: companions::Present,
    limits_bytes: Option<Vec<u8>>,
}

fn check_output_preflight(path: &Path, label: &str) -> Result<(), (OperationStatus, String)> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err((
            OperationStatus::UsageRefused,
            format!("{label} path must include a file name: {}", path.display()),
        ));
    }
    let parent = parent_dir_or_dot(path);
    match fs::metadata(parent) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err((
                OperationStatus::PublicationRefused,
                format!("{label} parent is not a directory: {}", parent.display()),
            ));
        }
        Err(e) => {
            return Err((
                OperationStatus::PublicationRefused,
                format!(
                    "{label} parent directory unavailable ({}): {e}",
                    parent.display()
                ),
            ));
        }
    }
    match fs::symlink_metadata(path) {
        Ok(_) => Err((
            OperationStatus::DestinationExists,
            format!("{label} already exists: {}", path.display()),
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err((
            OperationStatus::PublicationRefused,
            format!("cannot inspect {label} {}: {e}", path.display()),
        )),
    }
}

fn is_board_companion(config: &OperationConfig, path: &Path) -> bool {
    let companion_of = |board: &Path| {
        paths_may_alias(path, &board.with_file_name("fp-lib-table"))
            || ["kicad_pro", "kicad_dru"]
                .iter()
                .any(|ext| paths_may_alias(path, &board.with_extension(ext)))
    };
    companion_of(&config.output)
        || companion_of(&config.source)
        || fs::canonicalize(&config.source).is_ok_and(|board| companion_of(&board))
}

fn check_operation_result_preflight(config: &OperationConfig, bridge_path: Option<&Path>) -> bool {
    let Some(op_result_path) = &config.operation_result else {
        return false;
    };
    if is_board_companion(config, op_result_path)
        || check_output_preflight(op_result_path, "operation-result").is_err()
    {
        return false;
    }
    let mut others: Vec<&Path> = vec![&config.source, &config.output, &config.python];
    if let Some(r) = &config.rules {
        others.push(r);
    }
    if let Some(p) = &config.project {
        others.push(p);
    }
    if let Some(l) = &config.limits {
        others.push(l);
    }
    if let Some(b) = bridge_path.or(config.native_bridge.as_deref()) {
        others.push(b);
    }
    if let Some(sr) = &config.save_request {
        others.push(sr);
    }
    !others.iter().any(|p| paths_may_alias(op_result_path, p))
}

fn admit_optional_sidecar(
    path: &Path,
    present: bool,
    label: &str,
) -> Result<Option<(Vec<u8>, fs::Metadata, PathBuf)>, (OperationStatus, String)> {
    if !present {
        return Ok(None);
    }
    let (bytes, meta) = read_bounded_regular_with_meta(path, MAX_REQUEST_BYTES, label)
        .map_err(BoundedReadError::into_status)?;
    let canon = fs::canonicalize(path).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!("cannot resolve {label} {}: {e}", path.display()),
        )
    })?;
    Ok(Some((bytes, meta, canon)))
}

fn verify_sidecar_unchanged(
    path: &Path,
    present_after: bool,
    pre: &Option<(Vec<u8>, fs::Metadata, PathBuf)>,
    label: &str,
) -> Result<(), (OperationStatus, String)> {
    match (pre, present_after) {
        (None, false) => Ok(()),
        (None, true) => Err((
            OperationStatus::Invalid,
            format!("{label} appeared during read: {}", path.display()),
        )),
        (Some(_), false) => Err((
            OperationStatus::Invalid,
            format!("{label} disappeared during read: {}", path.display()),
        )),
        (Some((_, pre_meta, pre_canon)), true) => {
            let post_canon = fs::canonicalize(path).map_err(|e| {
                (
                    OperationStatus::Invalid,
                    format!("cannot re-resolve {label} {}: {e}", path.display()),
                )
            })?;
            if &post_canon != pre_canon {
                return Err((
                    OperationStatus::Invalid,
                    format!(
                        "{label} symlink/path changed during read: {} -> {}",
                        pre_canon.display(),
                        post_canon.display()
                    ),
                ));
            }
            let post_meta = fs::metadata(&post_canon).map_err(|e| {
                (
                    OperationStatus::Invalid,
                    format!(
                        "cannot inspect resolved {label} {}: {e}",
                        post_canon.display()
                    ),
                )
            })?;
            #[cfg(unix)]
            if (pre_meta.dev(), pre_meta.ino()) != (post_meta.dev(), post_meta.ino()) {
                return Err((
                    OperationStatus::Invalid,
                    format!(
                        "{label} changed during read (device/inode mismatch): {}",
                        path.display()
                    ),
                ));
            }
            #[cfg(not(unix))]
            let _ = (pre_meta, post_meta);
            Ok(())
        }
    }
}

fn admit_source_board_with_hook(
    source: &Path,
    result: &mut OperationResult,
    after_read_hook: Option<&mut dyn FnMut()>,
) -> Result<AdmittedSource, (OperationStatus, String)> {
    let canon_source = fs::canonicalize(source).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!("cannot resolve source {}: {e}", source.display()),
        )
    })?;
    result.source.canonical_path = Some(canon_source.display().to_string());

    let (sidecar_check, sidecar_res) = check_source_sidecars(source, Some(&canon_source));
    result.source.sidecar_check = sidecar_check.clone();
    sidecar_res?;

    let (source_bytes, open_meta) =
        read_bounded_regular_with_meta(source, MAX_REQUEST_BYTES, "source board")
            .map_err(BoundedReadError::into_status)?;
    let pro_path = canon_source.with_extension("kicad_pro");
    let dru_path = canon_source.with_extension("kicad_dru");
    let table_path = canon_source.with_file_name("fp-lib-table");
    let table_exists = || match fs::symlink_metadata(&table_path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err((
            OperationStatus::Invalid,
            format!("cannot inspect {}: {e}", table_path.display()),
        )),
    };
    let pre_table = admit_optional_sidecar(
        &table_path,
        table_exists()?,
        "project footprint library table",
    )?;
    let pre_pro = match admit_optional_sidecar(
        &pro_path,
        sidecar_check.kicad_pro_present,
        "project sidecar (.kicad_pro)",
    ) {
        Ok(v) => v,
        Err(e) => {
            result.source.sidecar_check.passed = false;
            return Err(e);
        }
    };
    let pre_dru = match admit_optional_sidecar(
        &dru_path,
        sidecar_check.kicad_dru_present,
        "custom rules sidecar (.kicad_dru)",
    ) {
        Ok(v) => v,
        Err(e) => {
            result.source.sidecar_check.passed = false;
            return Err(e);
        }
    };

    if let Some(hook) = after_read_hook {
        hook();
    }

    let canon_after = fs::canonicalize(source).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!("cannot re-resolve source {}: {e}", source.display()),
        )
    })?;
    let (recheck, recheck_res) = check_source_sidecars(source, Some(&canon_after));
    result.source.sidecar_check = recheck.clone();
    recheck_res?;

    if canon_after != canon_source {
        return Err((
            OperationStatus::Invalid,
            format!(
                "source board symlink/path changed during read: {} -> {}",
                canon_source.display(),
                canon_after.display()
            ),
        ));
    }
    let canon_meta = fs::metadata(&canon_after).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!(
                "cannot inspect resolved source {}: {e}",
                canon_after.display()
            ),
        )
    })?;
    #[cfg(unix)]
    if (open_meta.dev(), open_meta.ino()) != (canon_meta.dev(), canon_meta.ino()) {
        return Err((
            OperationStatus::Invalid,
            format!(
                "source board changed during read (device/inode mismatch): {}",
                source.display()
            ),
        ));
    }
    #[cfg(not(unix))]
    let _ = (open_meta, canon_meta);

    if let Err(e) = verify_sidecar_unchanged(
        &canon_after.with_extension("kicad_pro"),
        recheck.kicad_pro_present,
        &pre_pro,
        "project sidecar (.kicad_pro)",
    ) {
        result.source.sidecar_check.passed = false;
        return Err(e);
    }
    if let Err(e) = verify_sidecar_unchanged(
        &canon_after.with_extension("kicad_dru"),
        recheck.kicad_dru_present,
        &pre_dru,
        "custom rules sidecar (.kicad_dru)",
    ) {
        result.source.sidecar_check.passed = false;
        return Err(e);
    }

    verify_sidecar_unchanged(
        &table_path,
        table_exists()?,
        &pre_table,
        "project footprint library table",
    )?;
    let source_sha256 = sha256_hex(&source_bytes);
    result.source.source_sha256 = Some(source_sha256.clone());
    result.source.source_bytes = Some(source_bytes.len() as u64);
    let (project_bytes, project_sha256, project_canonical) = match pre_pro {
        Some((b, _, c)) => {
            let sha = sha256_hex(&b);
            (Some(b), Some(sha), Some(c))
        }
        None => (None, None, None),
    };
    let (dru_bytes, dru_sha256) = match pre_dru {
        Some((b, _, _)) => {
            let sha = sha256_hex(&b);
            (Some(b), Some(sha))
        }
        None => (None, None),
    };
    Ok(AdmittedSource {
        source_path: canon_source,
        source_bytes,
        source_sha256,
        project_bytes,
        project_sha256,
        project_canonical,
        dru_bytes,
        dru_sha256,
        footprint_table: pre_table.map(|(bytes, _, _)| bytes),
    })
}

fn phase_pre_snapshot_admission(
    config: &OperationConfig,
    result: &mut OperationResult,
) -> Result<AdmittedInputs, (OperationStatus, String)> {
    let t0 = Instant::now();
    result.operation_result_admitted = check_operation_result_preflight(config, None);
    let res = (|| -> Result<AdmittedInputs, (OperationStatus, String)> {
        if config.max_expansions == 0 || config.max_expansions > crate::model::MAX_EXPANSIONS {
            return Err((
                OperationStatus::UsageRefused,
                format!(
                    "max_expansions must be in 1..={}",
                    crate::model::MAX_EXPANSIONS
                ),
            ));
        }
        if config.timeout_ms < MIN_TIMEOUT_MS || config.timeout_ms > MAX_TIMEOUT_MS {
            return Err((
                OperationStatus::UsageRefused,
                format!("timeout-ms must be in {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}"),
            ));
        }
        if config.max_child_output_bytes < MIN_CHILD_OUTPUT_BYTES
            || config.max_child_output_bytes > MAX_CHILD_OUTPUT_BYTES
        {
            return Err((
                OperationStatus::UsageRefused,
                format!(
                    "max-child-output-bytes must be in {MIN_CHILD_OUTPUT_BYTES}..={MAX_CHILD_OUTPUT_BYTES}"
                ),
            ));
        }
        let bridge_path = resolve_native_bridge(config.native_bridge.as_deref())
            .map_err(|m| (OperationStatus::Invalid, m))?;
        let bridge_bytes = read_bounded_regular(&bridge_path, MAX_REQUEST_BYTES, "native-bridge")
            .map_err(BoundedReadError::into_status)?;
        let bridge_is_stock = sha256_hex(&bridge_bytes) == stock_bridge_sha256();
        result.operation_result_admitted =
            check_operation_result_preflight(config, Some(&bridge_path));

        let mut inputs: Vec<(&Path, &str)> = vec![
            (&config.source, "source"),
            (&bridge_path, "native-bridge"),
            (&config.python, "python"),
        ];
        if let Some(rp) = &config.rules {
            inputs.push((rp, "rules"));
        }
        if let Some(pp) = &config.project {
            inputs.push((pp, "project"));
        }
        if let Some(lim) = &config.limits {
            inputs.push((lim, "limits"));
        }
        let mut outputs: Vec<(&Path, &str)> = vec![(&config.output, "output")];
        if let Some(op_res) = &config.operation_result {
            outputs.push((op_res, "operation-result"));
        }
        if let Some(save_req) = &config.save_request {
            outputs.push((save_req, "save-request"));
        }
        for (out_p, out_lbl) in &outputs {
            if is_board_companion(config, out_p) {
                let msg = format!(
                    "{out_lbl} must be distinct from project and custom-rule files or the footprint library table: {}",
                    out_p.display()
                );
                return Err((OperationStatus::UsageRefused, msg));
            }
            for (in_p, in_lbl) in &inputs {
                if paths_may_alias(out_p, in_p) {
                    return Err((
                        OperationStatus::UsageRefused,
                        format!("{out_lbl} must be distinct from {in_lbl}"),
                    ));
                }
            }
        }
        for i in 0..outputs.len() {
            for j in (i + 1)..outputs.len() {
                if paths_may_alias(outputs[i].0, outputs[j].0) {
                    return Err((
                        OperationStatus::UsageRefused,
                        format!("{} must be distinct from {}", outputs[i].1, outputs[j].1),
                    ));
                }
            }
        }
        for (out_p, out_lbl) in &outputs {
            check_output_preflight(out_p, out_lbl)?;
        }

        let admitted_source = admit_source_board_with_hook(&config.source, result, None)?;

        if let Some(proj) = &config.project {
            let ext_ok = proj.extension().and_then(|e| e.to_str()) == Some("kicad_pro");
            let canon_src_stem = result
                .source
                .canonical_path
                .as_deref()
                .and_then(|s| Path::new(s).file_stem());
            if !ext_ok
                || proj.file_stem() != config.source.file_stem()
                || canon_src_stem.is_none()
                || proj.file_stem() != canon_src_stem
            {
                return Err((
                    OperationStatus::Invalid,
                    format!(
                        "--project {} must be a .kicad_pro file matching source board stem",
                        proj.display()
                    ),
                ));
            }
            let _ = read_bounded_regular(proj, MAX_REQUEST_BYTES, "project rules (--project)")
                .map_err(BoundedReadError::into_status)?;
            let canon_proj = fs::canonicalize(proj).map_err(|e| {
                (
                    OperationStatus::Invalid,
                    format!("cannot resolve --project {}: {e}", proj.display()),
                )
            })?;
            if canon_proj.file_stem() != canon_src_stem {
                return Err((
                    OperationStatus::Invalid,
                    format!(
                        "--project {} canonical target must match canonical source board stem",
                        proj.display()
                    ),
                ));
            }
            let canon_src_dir = result
                .source
                .canonical_path
                .as_deref()
                .and_then(|s| Path::new(s).parent());
            let proj_parent_canon = proj
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .canonicalize()
                .ok();
            let same_dir = proj_parent_canon.as_deref() == canon_src_dir;
            let matches_sidecar = admitted_source.project_canonical.as_ref() == Some(&canon_proj);
            if !same_dir && !matches_sidecar {
                return Err((
                    OperationStatus::Invalid,
                    format!(
                        "--project {} does not match source board directory",
                        proj.display()
                    ),
                ));
            }
            result.request.project_path = Some(proj.display().to_string());
        }

        if let Some(pro_bytes) = &admitted_source.project_bytes {
            crate::rules::parse_kicad_pro(pro_bytes)
                .map_err(|f| (map_routing_status(f.status), f.reason))?;
            if result.request.project_path.is_none() {
                if let Some(canon_src) = &result.source.canonical_path {
                    result.request.project_path = Some(
                        Path::new(canon_src)
                            .with_extension("kicad_pro")
                            .display()
                            .to_string(),
                    );
                }
            }
            result.request.project_sha256 = admitted_source.project_sha256.clone();
        }
        if let Some(dru_bytes) = &admitted_source.dru_bytes {
            // Keep the admitted identity even if a rule later refuses search.
            if let Some(canon_src) = &result.source.canonical_path {
                result.request.dru_path = Some(
                    Path::new(canon_src)
                        .with_extension("kicad_dru")
                        .display()
                        .to_string(),
                );
            }
            result.request.dru_sha256 = admitted_source.dru_sha256.clone();
            crate::kicad_format::sidecars::check_dru_framing(dru_bytes)
                .map_err(format_error_to_op_status)?;
            crate::rules::parse_kicad_dru(dru_bytes)
                .map_err(|f| (map_routing_status(f.status), f.reason))?;
        }

        let rules_bytes = match &config.rules {
            Some(rp) => {
                let rb = read_bounded_regular(rp, MAX_REQUEST_BYTES, "rules")
                    .map_err(BoundedReadError::into_status)?;
                result.request.rules_sha256 = Some(sha256_hex(&rb));
                Some(rb)
            }
            None => None,
        };

        let limits_bytes = match &config.limits {
            Some(lp) => {
                let lb = read_bounded_regular(lp, MAX_REQUEST_BYTES, "limits")
                    .map_err(BoundedReadError::into_status)?;
                result.request.limits_sha256 = Some(sha256_hex(&lb));
                result.budgets.work_limits = serde_json::from_slice::<Limits>(&lb).ok();
                Some(lb)
            }
            None => None,
        };

        // Relative library URIs may need different spelling at the destination.
        // Native export prepares that table before routing. Capture whether an
        // incumbent exists now, including the no-source-table conflict.
        let table = config.output.with_file_name("fp-lib-table");
        let incumbent = match fs::symlink_metadata(&table) {
            Ok(_) if admitted_source.footprint_table.is_some() => Some(
                read_bounded_regular(
                    &table,
                    MAX_REQUEST_BYTES,
                    "destination footprint library table",
                )
                .map_err(|e| (OperationStatus::PublicationRefused, e.into_status().1))?,
            ),
            Ok(_) => None,
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => {
                return Err((
                    OperationStatus::PublicationRefused,
                    format!("cannot inspect {}: {e}", table.display()),
                ))
            }
        };
        let destination_companions = companions::inspect(
            &config.output,
            admitted_source.project_bytes.as_deref(),
            admitted_source.dru_bytes.as_deref(),
            incumbent.as_deref(),
            companions::Present::default(),
        )
        .map_err(|reason| (OperationStatus::PublicationRefused, reason))?;
        Ok(AdmittedInputs {
            destination_companions,
            bridge_path,
            bridge_is_stock,
            source_path: admitted_source.source_path,
            source_bytes: admitted_source.source_bytes,
            source_sha256: admitted_source.source_sha256,
            rules_bytes,
            project_bytes: admitted_source.project_bytes,
            dru_bytes: admitted_source.dru_bytes,
            footprint_table: admitted_source.footprint_table,
            limits_bytes,
        })
    })();

    result.phases.push(PhaseRecord {
        phase: "pre_snapshot_admission".to_owned(),
        status: if res.is_ok() { "ok" } else { "failed" }.to_owned(),
        elapsed_ms: t0.elapsed().as_millis() as u64,
        detail: res.as_ref().err().map(|(_, m)| m.clone()),
        child: None,
    });
    res
}

fn route_control(deadline: Instant) -> crate::budget::RouteControl {
    crate::budget::RouteControl {
        deadline,
        cancelled: || cancellation_signal().is_some(),
    }
}

fn check_cancel_or_deadline(deadline: Instant) -> Result<(), (OperationStatus, String)> {
    if let Some(sig) = cancellation_signal() {
        return Err((
            OperationStatus::Cancelled,
            format!("cancelled by signal {sig}"),
        ));
    }
    if Instant::now() >= deadline {
        return Err((
            OperationStatus::OperationTimeout,
            "operation wall-clock timeout exceeded".to_owned(),
        ));
    }
    Ok(())
}

fn execute_phases(
    config: &OperationConfig,
    op_id: &str,
    start: Instant,
    result: &mut OperationResult,
    mut hooks: Option<CommitHooks<'_>>,
) -> Result<(), (OperationStatus, String)> {
    let deadline = start + Duration::from_millis(config.timeout_ms);
    let admitted = phase_pre_snapshot_admission(config, result)?;

    // Phase 2: snapshot_stage
    let t_stage = Instant::now();
    let mut staging_guard =
        OwnedTempDir::create_in(&std::env::temp_dir(), "kicad-route-op-", op_id).map_err(|e| {
            result.phases.push(PhaseRecord {
                phase: "snapshot_stage".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_stage.elapsed().as_millis() as u64,
                detail: Some(format!("cannot create staging directory: {e}")),
                child: None,
            });
            (
                OperationStatus::InternalError,
                format!("cannot create staging directory: {e}"),
            )
        })?;
    let staging_dir = staging_guard
        .path()
        .expect("freshly created staging dir")
        .to_path_buf();
    result.staging.dir = Some(staging_dir.display().to_string());
    result.staging.cleaned_up = false;

    // KiCad expands the PCB and project names in native drawings. Keep the
    // public stems, separating source and output even when their names match.
    let source_dir = staging_dir.join("input");
    let staged_source = source_dir
        .join(
            admitted
                .source_path
                .file_name()
                .expect("canonical board filename"),
        )
        .with_extension("kicad_pcb");
    let staged_rules = admitted
        .rules_bytes
        .as_ref()
        .map(|_| staging_dir.join("rules.json"));
    let staged_pro = admitted
        .project_bytes
        .as_ref()
        .map(|_| staged_source.with_extension("kicad_pro"));
    let staged_dru = admitted
        .dru_bytes
        .as_ref()
        .map(|_| staged_source.with_extension("kicad_dru"));
    let staged_limits = admitted
        .limits_bytes
        .as_ref()
        .map(|_| staging_dir.join("limits.json"));
    let stage_write_res = (|| -> std::io::Result<()> {
        let mut private = DirBuilder::new();
        #[cfg(unix)]
        private.mode(0o700);
        private.create(&source_dir)?;
        private.create(staging_dir.join("output"))?;
        write_file_create_new(&staged_source, &admitted.source_bytes, 0o600)?;
        if let Some(table) = &admitted.footprint_table {
            write_file_create_new(&source_dir.join("fp-lib-table"), table, 0o600)?;
        }
        if let (Some(rp), Some(rb)) = (&staged_rules, &admitted.rules_bytes) {
            write_file_create_new(rp, rb, 0o600)?;
        }
        if let (Some(pp), Some(pb)) = (&staged_pro, &admitted.project_bytes) {
            write_file_create_new(pp, pb, 0o600)?;
        }
        if let (Some(dp), Some(db)) = (&staged_dru, &admitted.dru_bytes) {
            write_file_create_new(dp, db, 0o600)?;
        }
        if let (Some(lp), Some(lb)) = (&staged_limits, &admitted.limits_bytes) {
            write_file_create_new(lp, lb, 0o600)?;
        }
        Ok(())
    })();
    if let Err(e) = stage_write_res {
        let msg = format!("cannot write staging snapshot: {e}");
        result.phases.push(PhaseRecord {
            phase: "snapshot_stage".to_owned(),
            status: "failed".to_owned(),
            elapsed_ms: t_stage.elapsed().as_millis() as u64,
            detail: Some(msg.clone()),
            child: None,
        });
        cleanup_staging(&mut staging_guard, result);
        return Err((OperationStatus::InternalError, msg));
    }
    result.source.snapshot_sha256 = Some(admitted.source_sha256.clone());
    result.phases.push(PhaseRecord {
        phase: "snapshot_stage".to_owned(),
        status: "ok".to_owned(),
        elapsed_ms: t_stage.elapsed().as_millis() as u64,
        detail: None,
        child: None,
    });

    let inner = execute_staged_phases(
        config,
        op_id,
        deadline,
        &admitted,
        &staging_dir,
        staging_guard.native_lease(),
        &staged_source,
        staged_rules.as_deref(),
        staged_pro.as_deref(),
        staged_limits.as_deref(),
        result,
        &mut hooks,
    );
    cleanup_staging(&mut staging_guard, result);
    inner
}

fn cleanup_staging(staging_guard: &mut OwnedTempDir, result: &mut OperationResult) {
    let t0 = Instant::now();
    match staging_guard.cleanup() {
        Ok(()) => {
            result.staging.cleaned_up = true;
            result.staging.cleanup_error = None;
            result.phases.push(PhaseRecord {
                phase: "cleanup".to_owned(),
                status: "ok".to_owned(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: None,
                child: None,
            });
        }
        Err(e) => {
            result.staging.cleaned_up = false;
            result.staging.cleanup_error = Some(e.clone());
            result.phases.push(PhaseRecord {
                phase: "cleanup".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: Some(e),
                child: None,
            });
        }
    }
}

fn push_failed_phase(
    result: &mut OperationResult,
    phase: &str,
    elapsed: Duration,
    detail: String,
    child: Option<ChildProcessRecord>,
) {
    result.phases.push(PhaseRecord {
        phase: phase.to_owned(),
        status: "failed".to_owned(),
        elapsed_ms: elapsed.as_millis() as u64,
        detail: Some(detail),
        child,
    });
}

fn summarize_routing(route_output: &crate::model::Output) -> RoutingSummary {
    RoutingSummary {
        diff_pairs: route_output.diff_pairs.clone(),
        bus_groups: route_output.bus_groups.clone(),
        result_version: route_output.version,
        status: serde_json::to_value(route_output.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned()),
        expanded_states: route_output.expanded_states,
        work_used: route_output.work_used,
        added_track_count: route_output.added_tracks.len(),
        added_via_count: route_output.added_vias.len(),
        removed_track_count: route_output.removed_track_ids.len(),
        request_sha256: route_output.request_sha256.clone(),
    }
}

struct NativeRouteStage<'a> {
    observer: Option<crate::BaselineObserver<'a>>,
    plan: crate::PortfolioPlan,
    dir: &'a Path,
    measurement: Option<(
        &'a AdmittedInputs,
        &'a Path,
        usize,
        Option<&'a std::process::ChildStdin>,
        &'a mut ValidationEvidence,
    )>,
}

impl<'a, P: AsRef<Path> + ?Sized> From<&'a P> for NativeRouteStage<'a> {
    fn from(dir: &'a P) -> Self {
        Self {
            dir: dir.as_ref(),
            observer: None,
            plan: crate::PortfolioPlan::Ordinary,
            measurement: None,
        }
    }
}

impl NativeRouteStage<'_> {
    fn solve(
        self,
        request: &[u8],
        deadline: Instant,
        threads: usize,
        result: &mut OperationResult,
    ) -> Result<crate::PortfolioOutcome, (OperationStatus, String)> {
        use crate::PortfolioPlan::{Ordinary, ReserveIslands};
        let route = |plan| {
            crate::solve_observed(
                request,
                Some(route_control(deadline)),
                threads,
                self.observer,
                plan,
            )
        };
        let Some((admitted, python, limit, lease, evidence)) = self.measurement else {
            return Ok(route(Ordinary));
        };
        if admitted.footprint_table.is_some() {
            return Ok(route(Ordinary));
        }

        // This last slot cannot outrank a completed ordinary arm. Respect
        // admission, cancellation and timeouts even if no route completed.
        let previous = if self.plan == ReserveIslands {
            let outcome = route(self.plan);
            if !matches!(
                outcome.output.status,
                Status::Unroutable | Status::BudgetExhausted | Status::WorkExhausted
            ) {
                return Ok(outcome);
            }
            check_cancel_or_deadline(deadline)?;
            result.threads_used = outcome.threads_used;
            Some(outcome)
        } else {
            None
        };
        let start = Instant::now();
        let attempt = measured_refill::initial(
            request, self.dir, admitted, python, deadline, limit, lease, evidence, result,
        );
        Self::finish_measurement(
            attempt,
            previous,
            start.elapsed(),
            threads,
            evidence,
            result,
        )
        .map(|chosen| chosen.unwrap_or_else(|| route(Ordinary)))
    }

    fn finish_measurement(
        attempt: Result<Option<measured_refill::Measured>, (OperationStatus, String)>,
        previous: Option<crate::PortfolioOutcome>,
        elapsed: Duration,
        threads: usize,
        evidence: &mut ValidationEvidence,
        result: &mut OperationResult,
    ) -> Result<Option<crate::PortfolioOutcome>, (OperationStatus, String)> {
        use measured_refill::Measured;
        let rejected_draft = matches!(attempt, Ok(Some(Measured::RejectedDraft(_))));
        let failure = match attempt {
            Ok(Some(Measured::Connected(output))) => {
                evidence.measured_route = true;
                return Ok(Some(crate::PortfolioOutcome {
                    output,
                    threads_used: if previous.is_some() { threads } else { 1 },
                    winning_arm: previous.is_some().then(|| "measured_islands".into()),
                    alternates: vec![],
                }));
            }
            Ok(Some(Measured::Disconnected(why))) => (OperationStatus::BudgetExhausted, why),
            Ok(Some(Measured::RejectedDraft(why))) => {
                (OperationStatus::NativeValidationFailed, why)
            }
            Ok(None) => return Ok(previous),
            Err(failure) => failure,
        };
        // Keep the public portfolio's baseline stopping condition when
        // the final search misses. Record the separate search cost too.
        if let Some(outcome) = previous {
            let (states, work) = result
                .routing
                .as_ref()
                .map_or((0, 0), |r| (r.expanded_states, r.work_used));
            push_failed_phase(
                result,
                "measured_islands",
                elapsed,
                format!(
                    "{:?}, {states} expansions, {work} work, {}",
                    failure.0, failure.1
                ),
                None,
            );
            // Only the speculative draft was rejected. Never fall back on
            // missing evidence, altered copper, cancellation or tool failure.
            if rejected_draft
                || matches!(
                    failure.0,
                    OperationStatus::Unroutable
                        | OperationStatus::BudgetExhausted
                        | OperationStatus::WorkExhausted
                )
            {
                return Ok(Some(outcome));
            }
        }
        Err(failure)
    }
}

fn phase_rust_route_with_hook<'a>(
    request_bytes: &[u8],
    req_sha: &str,
    source_sha256: &str,
    stage: impl Into<NativeRouteStage<'a>>,
    deadline: Instant,
    threads: usize,
    result: &mut OperationResult,
    after_route_hook: Option<&mut dyn FnMut()>,
) -> Result<
    (
        crate::model::Output,
        PathBuf,
        Vec<(String, crate::model::Output)>,
    ),
    (OperationStatus, String),
> {
    let stage = stage.into();
    let staging_dir = stage.dir;
    if let Err(err) = check_cancel_or_deadline(deadline) {
        push_failed_phase(result, "rust_route", Duration::ZERO, err.1.clone(), None);
        return Err(err);
    }
    let t_route = Instant::now();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        stage.solve(request_bytes, deadline, threads, result)
    }))
    .unwrap_or_else(|_| {
        Err((
            OperationStatus::InternalError,
            "routing executor panicked, edits discarded".to_owned(),
        ))
    })
    .inspect_err(|(_, why)| {
        push_failed_phase(result, "rust_route", t_route.elapsed(), why.clone(), None)
    })?;
    result.threads_used = outcome.threads_used;
    result.winning_arm = outcome.winning_arm;
    let route_output = outcome.output;
    let mut alternates = outcome.alternates;
    result.routing = Some(summarize_routing(&route_output));
    if let Some(hook) = after_route_hook {
        hook();
    }
    if let Err(err) = check_cancel_or_deadline(deadline) {
        push_failed_phase(result, "rust_route", t_route.elapsed(), err.1.clone(), None);
        return Err(err);
    }
    if route_output.version != RESULT_VERSION
        || route_output.request_sha256.as_deref() != Some(req_sha)
    {
        let msg = "routing output version or request_sha256 mismatch".to_owned();
        push_failed_phase(result, "rust_route", t_route.elapsed(), msg.clone(), None);
        return Err((OperationStatus::InternalError, msg));
    }
    if route_output.status != Status::Complete {
        let st = map_routing_status(route_output.status);
        let msg = route_output
            .reason
            .clone()
            .unwrap_or_else(|| "routing failed".to_owned());
        push_failed_phase(result, "rust_route", t_route.elapsed(), msg.clone(), None);
        return Err((st, msg));
    }
    if route_output.source_id != source_sha256 {
        let msg = "routing output source_id does not match staged snapshot".to_owned();
        push_failed_phase(result, "rust_route", t_route.elapsed(), msg.clone(), None);
        return Err((OperationStatus::InternalError, msg));
    }

    let staged_plan = staging_dir.join("plan.json");
    let plan_bytes = match serde_json::to_vec(&route_output) {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("cannot serialize routing output: {e}");
            push_failed_phase(result, "rust_route", t_route.elapsed(), msg.clone(), None);
            return Err((OperationStatus::InternalError, msg));
        }
    };
    if let Err(e) = write_file_create_new(&staged_plan, &plan_bytes, 0o600) {
        let msg = format!("cannot write staging plan.json: {e}");
        push_failed_phase(result, "rust_route", t_route.elapsed(), msg.clone(), None);
        return Err((OperationStatus::InternalError, msg));
    }
    alternates.retain(|(_, alt)| {
        alt.version == RESULT_VERSION
            && alt.status == Status::Complete
            && alt.request_sha256.as_deref() == Some(req_sha)
            && alt.source_id == source_sha256
            && alt.removed_track_ids.is_empty()
    });
    result.phases.push(PhaseRecord {
        phase: "rust_route".to_owned(),
        status: "ok".to_owned(),
        elapsed_ms: t_route.elapsed().as_millis() as u64,
        detail: None,
        child: None,
    });
    Ok((route_output, staged_plan, alternates))
}

fn format_error_to_op_status(err: FormatError) -> (OperationStatus, String) {
    match err {
        FormatError::Invalid(m) | FormatError::Io(m) => (OperationStatus::Invalid, m),
        FormatError::Unsupported(m) | FormatError::Fallback(_, m) => {
            (OperationStatus::Unsupported, m)
        }
        FormatError::AdmissionExceeded(m) => (OperationStatus::AdmissionExceeded, m),
        FormatError::NativeValidation(m) => (OperationStatus::NativeValidationFailed, m),
    }
}

fn detect_unselected_teardrop_nets(
    saved_board_bytes: &[u8],
    selected_names: &BTreeSet<String>,
) -> Result<Vec<String>, (OperationStatus, String)> {
    let mut outside: BTreeSet<String> =
        export::detect_unselected_refill_teardrops(saved_board_bytes, selected_names)
            .map_err(format_error_to_op_status)?
            .into_iter()
            .collect();
    let text = std::str::from_utf8(saved_board_bytes).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!("saved board is not valid UTF-8: {e}"),
        )
    })?;
    let root = parse_single_root(text, false).map_err(format_error_to_op_status)?;
    let mut net_by_id: BTreeMap<i64, String> = BTreeMap::new();
    for n in root.find_children("net") {
        let ch = n.children();
        if let (Some(id_s), Some(name)) = (
            ch.first().and_then(|x| x.as_str()),
            ch.get(1).and_then(|x| x.as_str()),
        ) {
            if let Ok(id) = id_s.parse::<i64>() {
                net_by_id.insert(id, name.to_owned());
            }
        }
    }
    let check_zone = |z: &SexprNode<'_>, outside: &mut BTreeSet<String>| {
        if !export::is_teardrop_zone(z) {
            return;
        }
        if let Some(nn) = z
            .find_child("net_name")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            if !nn.is_empty() && !selected_names.contains(nn) {
                outside.insert(nn.to_owned());
                return;
            }
        }
        if let Some(net_node) = z
            .find_child("net")
            .and_then(|n| n.children().first())
            .and_then(|n| n.as_str())
        {
            if let Ok(id) = net_node.parse::<i64>() {
                if id > 0 {
                    if let Some(name) = net_by_id.get(&id) {
                        if !name.is_empty() && !selected_names.contains(name) {
                            outside.insert(name.clone());
                        }
                    }
                }
            } else if !net_node.is_empty() && !selected_names.contains(net_node) {
                outside.insert(net_node.to_owned());
            }
        }
    };
    for z in root.find_children("zone") {
        check_zone(z, &mut outside);
    }
    for fp in root.find_children("footprint") {
        for z in fp.find_children("zone") {
            check_zone(z, &mut outside);
        }
    }
    Ok(outside.into_iter().collect())
}

fn compute_published_fp_lib_table(
    table: &[u8],
    canonical_source: &Path,
    output: &Path,
) -> Result<Vec<u8>, (OperationStatus, String)> {
    let source_dir = parent_dir_or_dot(canonical_source);
    let dest_parent = parent_dir_or_dot(output);
    let dest_dir = fs::canonicalize(dest_parent).map_err(|e| {
        (
            OperationStatus::PublicationRefused,
            format!(
                "cannot resolve destination directory {}: {e}",
                dest_parent.display()
            ),
        )
    })?;
    let mut desired = relocated_footprint_table(table, source_dir, Some(&dest_dir))
        .map_err(format_error_to_op_status)?;
    let incumbent_path = output.with_file_name("fp-lib-table");
    match fs::symlink_metadata(&incumbent_path) {
        Ok(_) => {
            let incumbent = read_bounded_regular(
                &incumbent_path,
                MAX_REQUEST_BYTES,
                "destination footprint library table",
            )
            .map_err(|e| (OperationStatus::PublicationRefused, e.into_status().1))?;
            if incumbent != desired
                && equivalent_tables(table, source_dir, &incumbent, &dest_dir).unwrap_or(false)
            {
                desired = incumbent;
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err((
                OperationStatus::PublicationRefused,
                format!("cannot inspect {}: {e}", incumbent_path.display()),
            ));
        }
    }
    Ok(desired)
}

fn json_strict_i64(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn apply_rules_and_limits_to_input(
    input: &mut Input,
    rules_bytes: Option<&[u8]>,
    limits_bytes: Option<&[u8]>,
) -> Result<(), (OperationStatus, String)> {
    if let Some(raw) = rules_bytes {
        let obj = parse_json_object_no_dup_keys(raw).map_err(format_error_to_op_status)?;
        let required = ["width_nm", "clearance_nm", "grid_nm", "edge_clearance_nm"];
        let optional = [
            "hole_clearance_nm",
            "same_net_hole_clearance_nm",
            "solder_mask_expansion_nm",
            "solder_mask_min_width_nm",
            "solder_mask_to_copper_clearance_nm",
        ];
        for key in required {
            if !obj.contains_key(key) {
                return Err((
                    OperationStatus::Invalid,
                    "all four explicit routing rules are required".to_owned(),
                ));
            }
        }
        for (key, val) in &obj {
            let is_req = required.contains(&key.as_str());
            let is_opt = optional.contains(&key.as_str());
            if !is_req && !is_opt {
                return Err((
                    OperationStatus::Invalid,
                    "all four explicit routing rules are required".to_owned(),
                ));
            }
            let n = json_strict_i64(val).ok_or_else(|| {
                (
                    OperationStatus::Invalid,
                    if is_req {
                        "routing rules must be positive integer nanometres".to_owned()
                    } else {
                        "optional routing rules must be nonnegative integer nanometres".to_owned()
                    },
                )
            })?;
            if is_req && n <= 0 {
                return Err((
                    OperationStatus::Invalid,
                    "routing rules must be positive integer nanometres".to_owned(),
                ));
            }
            if is_opt && n < 0 {
                return Err((
                    OperationStatus::Invalid,
                    "optional routing rules must be nonnegative integer nanometres".to_owned(),
                ));
            }
        }
        let mut r = Rules {
            width_nm: json_strict_i64(&obj["width_nm"]).unwrap_or(0),
            clearance_nm: json_strict_i64(&obj["clearance_nm"]).unwrap_or(0),
            grid_nm: json_strict_i64(&obj["grid_nm"]).unwrap_or(0),
            edge_clearance_nm: json_strict_i64(&obj["edge_clearance_nm"]).unwrap_or(0),
            hole_clearance_nm: obj
                .get("hole_clearance_nm")
                .and_then(json_strict_i64)
                .unwrap_or(0),
            same_net_hole_clearance_nm: obj
                .get("same_net_hole_clearance_nm")
                .and_then(json_strict_i64)
                .unwrap_or(0),
            solder_mask_expansion_nm: obj
                .get("solder_mask_expansion_nm")
                .and_then(json_strict_i64)
                .unwrap_or(0),
            solder_mask_min_width_nm: obj
                .get("solder_mask_min_width_nm")
                .and_then(json_strict_i64)
                .unwrap_or(0),
            solder_mask_to_copper_clearance_nm: obj
                .get("solder_mask_to_copper_clearance_nm")
                .and_then(json_strict_i64)
                .unwrap_or(0),
        };
        if let Some(bds) = &input.board_design_settings {
            for (k, val, floor) in [
                ("width_nm", r.width_nm, bds.min_track_width_nm),
                ("clearance_nm", r.clearance_nm, bds.min_clearance_nm),
                (
                    "edge_clearance_nm",
                    r.edge_clearance_nm,
                    bds.min_edge_clearance_nm,
                ),
            ] {
                if val < floor {
                    return Err((
                        OperationStatus::Invalid,
                        format!("{k}={val} is below native floor {floor}"),
                    ));
                }
            }
            let has_drills = !input.holes.is_empty()
                || input.pads.iter().any(|p| p.drill.is_some())
                || !input.vias.is_empty();
            if has_drills {
                r.hole_clearance_nm = r.hole_clearance_nm.max(bds.min_hole_clearance_nm);
            }
            if bds.solder_mask_expansion_nm > 0 {
                r.solder_mask_expansion_nm =
                    r.solder_mask_expansion_nm.max(bds.solder_mask_expansion_nm);
            }
            if bds.solder_mask_min_width_nm > 0 {
                r.solder_mask_min_width_nm =
                    r.solder_mask_min_width_nm.max(bds.solder_mask_min_width_nm);
            }
            if bds.solder_mask_to_copper_clearance_nm > 0 {
                r.solder_mask_to_copper_clearance_nm = r
                    .solder_mask_to_copper_clearance_nm
                    .max(bds.solder_mask_to_copper_clearance_nm);
            }
        }
        input.rules = r;
    }
    if let Some(raw) = limits_bytes {
        check_json_object_no_dup_keys(raw).map_err(format_error_to_op_status)?;
        let limits: Limits = serde_json::from_slice(raw).map_err(|e| {
            (
                OperationStatus::Invalid,
                format!("invalid limits JSON: {e}"),
            )
        })?;
        input.limits = limits;
    }
    Ok(())
}

fn serialize_request_input(
    input: &Input,
    has_rules: bool,
    has_limits: bool,
) -> Result<Vec<u8>, (OperationStatus, String)> {
    let mut val = serde_json::to_value(input).map_err(|e| {
        (
            OperationStatus::InternalError,
            format!("cannot serialize exported request JSON: {e}"),
        )
    })?;
    if let Some(obj) = val.as_object_mut() {
        if !has_rules {
            obj.remove("rules");
        }
        if !has_limits {
            obj.remove("limits");
        }
    }
    let bytes = serde_json::to_vec(&val).map_err(|e| {
        (
            OperationStatus::InternalError,
            format!("cannot encode exported request JSON: {e}"),
        )
    })?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err((
            OperationStatus::AdmissionExceeded,
            format!("exported JSON exceeds {MAX_REQUEST_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

fn write_drc_sidecars(
    board_path: &Path,
    drc_pro_bytes: Option<&[u8]>,
    dru_bytes: Option<&[u8]>,
    fp_table_bytes: Option<&[u8]>,
) -> Result<(), (OperationStatus, String)> {
    if let Some(table) = fp_table_bytes {
        let tbl_path = board_path.with_file_name("fp-lib-table");
        write_file_create_new(&tbl_path, table, 0o644).map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                format!("cannot write DRC fp-lib-table {}: {e}", tbl_path.display()),
            )
        })?;
    }
    if let Some(pro) = drc_pro_bytes {
        let pro_path = board_path.with_extension("kicad_pro");
        write_file_create_new(&pro_path, pro, 0o644).map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                format!("cannot write DRC .kicad_pro {}: {e}", pro_path.display()),
            )
        })?;
    }
    if let Some(dru) = dru_bytes {
        let dru_path = board_path.with_extension("kicad_dru");
        write_file_create_new(&dru_path, dru, 0o644).map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                format!("cannot write DRC .kicad_dru {}: {e}", dru_path.display()),
            )
        })?;
    }
    Ok(())
}

fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path)
}

fn seed_kicad_config_dir(dst_root: &Path) {
    let src_root = std::env::var_os("KICAD_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(|p| PathBuf::from(p).join("kicad"))
                .filter(|p| p.is_dir())
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|p| PathBuf::from(p).join(".config").join("kicad"))
                .filter(|p| p.is_dir())
        });
    let Some(src_root) = src_root else {
        return;
    };
    fn copy_dir_bounded(src: &Path, dst: &Path, depth: usize) {
        if depth > 2 {
            return;
        }
        let Ok(entries) = fs::read_dir(src) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if ft.is_dir() {
                if create_dir_0700(&dst_path).is_ok() {
                    copy_dir_bounded(&src_path, &dst_path, depth + 1);
                }
            } else if ft.is_file() {
                if let Ok(bytes) =
                    read_bounded_regular(&src_path, MAX_REQUEST_BYTES, "kicad config")
                {
                    let _ = write_file_create_new(&dst_path, &bytes, 0o600);
                }
            }
        }
    }
    copy_dir_bounded(&src_root, dst_root, 0);
}

fn run_isolated_kicad_cli(
    board_path: &Path,
    mut args: Vec<OsString>,
    label: &str,
    abandoned: Option<&AtomicBool>,
    deadline: Instant,
    max_child_output_bytes: usize,
    stage_lease: Option<&std::process::ChildStdin>,
) -> Result<ChildProcessRecord, (OperationStatus, String, Option<ChildProcessRecord>)> {
    let seq = OP_SEQ.fetch_add(1, Ordering::Relaxed);
    let env_root = board_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".kicad-cli-env-{seq}"));
    let cli_home = env_root.join("home");
    let cli_tmp = env_root.join("tmp");
    let cli_xdg_data = env_root.join("xdg_data");
    let cli_xdg_config = env_root.join("xdg_config");
    let cli_xdg_cache = env_root.join("xdg_cache");
    let cli_xdg_runtime = env_root.join("xdg_runtime");
    let cli_kicad_config = env_root.join("kicad_config");
    for d in [
        &env_root,
        &cli_home,
        &cli_tmp,
        &cli_xdg_data,
        &cli_xdg_config,
        &cli_xdg_cache,
        &cli_xdg_runtime,
        &cli_kicad_config,
    ] {
        if let Err(e) = create_dir_0700(d) {
            return Err((
                OperationStatus::ChildProcessError,
                format!("cannot prepare isolated kicad-cli env {}: {e}", d.display()),
                None,
            ));
        }
    }
    seed_kicad_config_dir(&cli_kicad_config);

    args.push(board_path.as_os_str().to_os_string());

    let extra_env: [(&str, &Path); 9] = [
        ("HOME", &cli_home),
        ("TMPDIR", &cli_tmp),
        ("TEMP", &cli_tmp),
        ("TMP", &cli_tmp),
        ("XDG_DATA_HOME", &cli_xdg_data),
        ("XDG_CONFIG_HOME", &cli_xdg_config),
        ("XDG_CACHE_HOME", &cli_xdg_cache),
        ("XDG_RUNTIME_DIR", &cli_xdg_runtime),
        ("KICAD_CONFIG_HOME", &cli_kicad_config),
    ];
    let outcome = run_bounded_child_with_env(
        Path::new("kicad-cli"),
        &args,
        deadline,
        max_child_output_bytes,
        stage_lease,
        &extra_env,
        Stdio::null(),
        abandoned,
    );
    if !outcome.succeeded() {
        let (st, msg) = parse_child_failure(&outcome, label);
        let mapped = match st {
            OperationStatus::Cancelled
            | OperationStatus::OperationTimeout
            | OperationStatus::ChildOutputExceeded => st,
            _ => OperationStatus::NativeValidationFailed,
        };
        return Err((mapped, msg, Some(outcome.record)));
    }
    if outcome.console_error {
        let tail = outcome.console_tail.as_deref().unwrap_or("console error");
        return Err((
            OperationStatus::NativeValidationFailed,
            format!("{label} emitted console error: {tail}"),
            Some(outcome.record),
        ));
    }
    Ok(outcome.record)
}

fn run_kicad_cli_drc(
    board_path: &Path,
    report_path: &Path,
    refill_and_save: bool,
    abandoned: Option<&AtomicBool>,
    deadline: Instant,
    max_child_output_bytes: usize,
    stage_lease: Option<&std::process::ChildStdin>,
) -> Result<
    (apply::DrcReport, ChildProcessRecord),
    (OperationStatus, String, Option<ChildProcessRecord>),
> {
    let mut args: Vec<OsString> = vec![
        "pcb".into(),
        "drc".into(),
        "--format".into(),
        "json".into(),
        "--severity-all".into(),
        "--all-track-errors".into(),
        "--units".into(),
        "mm".into(),
    ];
    if refill_and_save {
        args.push("--refill-zones".into());
        args.push("--save-board".into());
    }
    args.push("--output".into());
    args.push(report_path.as_os_str().to_os_string());
    let child = run_isolated_kicad_cli(
        board_path,
        args,
        "native DRC",
        abandoned,
        deadline,
        max_child_output_bytes,
        stage_lease,
    )?;
    let bytes =
        read_bounded_regular(report_path, MAX_REQUEST_BYTES, "native DRC report").map_err(|e| {
            (
                OperationStatus::NativeValidationFailed,
                format!("native DRC report unavailable: {}", e.into_status().1),
                Some(child.clone()),
            )
        })?;
    let parsed = apply::parse_drc_report(&bytes).map_err(|e| {
        let msg = match e {
            FormatError::NativeValidation(m) => m,
            other => format!("native DRC did not produce a valid result: {other}"),
        };
        (
            OperationStatus::NativeValidationFailed,
            msg,
            Some(child.clone()),
        )
    })?;
    Ok((parsed, child))
}

// A full native check of the first draft has already shown that the
// source needs a repair. On legacy boards we can stabilize KiCad's new
// fields before checking the repair instead of repeating its refill.
#[allow(clippy::too_many_arguments)]
fn upgrade_legacy_repair(
    source: &[u8],
    before: &SavedBeforeDrc,
    plan: &Output,
    draft: &[u8],
    net_names: &BTreeMap<u32, String>,
    stage: impl FnOnce() -> Result<PathBuf, (OperationStatus, String)>,
    deadline: Instant,
    max_child_output_bytes: usize,
    stage_lease: Option<&std::process::ChildStdin>,
    result: &mut OperationResult,
) -> Result<Option<Vec<u8>>, (OperationStatus, String, Option<ChildProcessRecord>)> {
    let started = Instant::now();
    let Some(reference) = legacy_fields::stable_fields(source, &before.board_bytes) else {
        return Ok(None);
    };
    let path = stage().map_err(|(st, msg)| (st, msg, None))?;
    let upgrade = run_isolated_kicad_cli(
        &path,
        vec!["pcb".into(), "upgrade".into()],
        "native board upgrade",
        None,
        deadline,
        max_child_output_bytes,
        stage_lease,
    );
    let child = match upgrade {
        Ok(child) => child,
        // Older installations need not support pcb upgrade. Leave the
        // original draft and its ordinary migration check intact.
        Err((OperationStatus::NativeValidationFailed, msg, child)) => {
            push_failed_phase(
                result,
                "native_repair_upgrade",
                started.elapsed(),
                msg,
                child,
            );
            return Ok(None);
        }
        Err(failure) => return Err(failure),
    };
    let proposal = read_bounded_regular(&path, MAX_CANDIDATE_BYTES, "upgraded repair")
        .ok()
        .and_then(|raw| legacy_fields::stable_fields(source, &raw))
        .filter(|bytes| {
            let name = |net| net_names.get(&net).map(String::as_str);
            let tracks = plan
                .added_tracks
                .iter()
                .map(|t| ("segment", t.id.as_str(), name(t.net)));
            let vias = plan
                .added_vias
                .iter()
                .map(|v| ("via", v.id.as_str(), name(v.net)));
            legacy_fields::same_design(&reference, bytes, draft, tracks.chain(vias))
        });
    let detail = if proposal.is_some() {
        "staged converted footprint IDs for native repair"
    } else {
        "retained original repair after checking the native conversion"
    };
    result.phases.push(PhaseRecord {
        phase: "native_repair_upgrade".into(),
        status: "ok".into(),
        detail: Some(detail.into()),
        elapsed_ms: started.elapsed().as_millis() as u64,
        child: Some(child),
    });
    Ok(proposal)
}

struct SavedBeforeDrc {
    simple_pours: Option<stable_pour::Reference>,
    board_path: PathBuf,
    board_bytes: Vec<u8>,
    report: apply::DrcReport,
    child: Option<ChildProcessRecord>,
}

// Owned by one staged operation. No path lookup or reuse across operations.
struct ValidationEvidence {
    reference: Option<SavedBeforeDrc>,
    checked: Option<early_drc::Checked>,
    // A standalone measurement has no portfolio winner. This describes
    // the accepted plan, independently of whether its DRC can be reused.
    measured_route: bool,
    apply_started: Option<Instant>,
}

struct RustExportStep {
    request_bytes: Vec<u8>,
    staged_request: PathBuf,
    published_table: Option<Vec<u8>>,
    refill_mode: RefillMode,
    child: Option<ChildProcessRecord>,
}

enum RustExportOutcome {
    Exported(RustExportStep),
    Fallback {
        reason: kicad_format::FallbackReason,
        detail: String,
        has_copper_zones: bool,
    },
}

fn prepare_drc_pro_bytes(
    project_bytes: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, (OperationStatus, String)> {
    match project_bytes {
        Some(raw) => clear_drc_exclusions(raw)
            .map(Some)
            .map_err(format_error_to_op_status),
        None => Ok(None),
    }
}

fn prepare_before_drc_in_dir(
    before_dir: &Path,
    admitted: &AdmittedInputs,
    drc_pro_bytes: Option<&[u8]>,
    refill_and_save: bool,
    abandoned: Option<&AtomicBool>,
    deadline: Instant,
    max_child_output_bytes: usize,
    stage_lease: Option<&std::process::ChildStdin>,
) -> Result<SavedBeforeDrc, (OperationStatus, String, Option<ChildProcessRecord>)> {
    fs::create_dir_all(before_dir).map_err(|e| {
        (
            OperationStatus::ChildProcessError,
            format!("cannot create before DRC directory: {e}"),
            None,
        )
    })?;
    let source_name = admitted
        .source_path
        .file_name()
        .unwrap_or_else(|| OsStr::new("source.kicad_pcb"));
    let before_board = before_dir.join(source_name);
    write_file_create_new(&before_board, &admitted.source_bytes, 0o644).map_err(|e| {
        (
            OperationStatus::ChildProcessError,
            format!("cannot write before DRC board: {e}"),
            None,
        )
    })?;
    let before_fp = if let Some(tbl) = admitted.footprint_table.as_deref() {
        let src_dir = parent_dir_or_dot(&admitted.source_path);
        let rel = relocated_footprint_table(tbl, src_dir, Some(before_dir)).map_err(|e| {
            let (st, msg) = format_error_to_op_status(e);
            (st, msg, None)
        })?;
        Some(rel)
    } else {
        None
    };
    write_drc_sidecars(
        &before_board,
        drc_pro_bytes,
        admitted.dru_bytes.as_deref(),
        before_fp.as_deref(),
    )
    .map_err(|(st, msg)| (st, msg, None))?;
    let report_path = before_dir.join("before-drc.json");
    let (report, child) = run_kicad_cli_drc(
        &before_board,
        &report_path,
        refill_and_save,
        abandoned,
        deadline,
        max_child_output_bytes,
        stage_lease,
    )?;
    let board_bytes = if refill_and_save {
        read_bounded_regular(&before_board, MAX_CANDIDATE_BYTES, "refilled source board").map_err(
            |e| {
                let (st, msg) = e.into_status();
                (st, msg, Some(child.clone()))
            },
        )?
    } else {
        admitted.source_bytes.clone()
    };
    let simple_pours = if refill_and_save && admitted.bridge_is_stock {
        stable_pour::Reference::from_save(
            &board_bytes,
            report.raw.get("kicad_version").and_then(|v| v.as_str()),
        )
    } else {
        None
    };
    Ok(SavedBeforeDrc {
        simple_pours,
        board_path: before_board,
        board_bytes,
        report,
        child: Some(child),
    })
}

fn run_rust_export(
    config: &OperationConfig,
    admitted: &AdmittedInputs,
    staging_dir: &Path,
    deadline: Instant,
    stage_lease: Option<&std::process::ChildStdin>,
    saved_before_drc: &mut Option<SavedBeforeDrc>,
) -> Result<RustExportOutcome, (OperationStatus, String, Option<ChildProcessRecord>)> {
    let text = std::str::from_utf8(&admitted.source_bytes).map_err(|e| {
        (
            OperationStatus::Invalid,
            format!("source board is not valid UTF-8: {e}"),
            None,
        )
    })?;
    let root = sexpr::parse_single_root(text, false).map_err(|e| {
        let (st, msg) = format_error_to_op_status(e);
        (st, msg, None)
    })?;
    if let Err(err) = export::precheck_board(
        &root,
        export::ExportOptions {
            max_expansions: config.max_expansions,
            zones_refilled: true,
        },
    ) {
        return match err {
            FormatError::Fallback(reason, detail) => Ok(RustExportOutcome::Fallback {
                reason,
                detail,
                has_copper_zones: export::has_copper_zones(&root),
            }),
            other => {
                let (st, msg) = format_error_to_op_status(other);
                Err((st, msg, None))
            }
        };
    }

    let published_table = if let Some(tbl) = admitted.footprint_table.as_deref() {
        let bytes = compute_published_fp_lib_table(tbl, &admitted.source_path, &config.output)
            .map_err(|(st, msg)| (st, msg, None))?;
        companions::inspect(
            &config.output,
            admitted.project_bytes.as_deref(),
            admitted.dru_bytes.as_deref(),
            Some(&bytes),
            admitted.destination_companions,
        )
        .map_err(|msg| (OperationStatus::PublicationRefused, msg, None))?;
        Some(bytes)
    } else {
        None
    };

    let has_copper_zones = export::has_copper_zones(&root);
    let mut export_child = None;
    let export_board_bytes: &[u8] = if has_copper_zones {
        let drc_pro_bytes = prepare_drc_pro_bytes(admitted.project_bytes.as_deref())
            .map_err(|(st, msg)| (st, msg, None))?;
        let before_dir = staging_dir.join("before-drc");
        let reference = || {
            prepare_before_drc_in_dir(
                &before_dir,
                admitted,
                drc_pro_bytes.as_deref(),
                true,
                None,
                deadline,
                config.max_child_output_bytes,
                stage_lease,
            )
        };
        #[cfg(feature = "cuda")]
        let reference = || crate::cuda::during_reference(config.threads, reference);
        let saved = reference()?;
        export_child = saved.child.clone();
        *saved_before_drc = Some(saved);
        &saved_before_drc
            .as_ref()
            .expect("saved before drc")
            .board_bytes
    } else {
        &admitted.source_bytes
    };

    let mut exp = match export::export_with_original(
        export_board_bytes,
        admitted.project_bytes.as_deref(),
        admitted.dru_bytes.as_deref(),
        export::ExportOptions {
            max_expansions: config.max_expansions,
            zones_refilled: has_copper_zones,
        },
        Some(&root),
    ) {
        Ok(res) => res,
        Err(FormatError::Fallback(reason, detail)) => {
            return Ok(RustExportOutcome::Fallback {
                reason,
                detail,
                has_copper_zones,
            });
        }
        Err(other) => {
            let (st, msg) = format_error_to_op_status(other);
            return Err((st, msg, export_child));
        }
    };
    exp.input.source_id = admitted.source_sha256.clone();
    apply_rules_and_limits_to_input(
        &mut exp.input,
        admitted.rules_bytes.as_deref(),
        admitted.limits_bytes.as_deref(),
    )
    .map_err(|(st, msg)| (st, msg, export_child.clone()))?;
    if config.routing_options != crate::model::RoutingOptions::default() {
        exp.input.routing_options = Some(config.routing_options.clone());
    }
    // Both exporters serialize the typed request after applying explicit routing
    // options. A saved request can then be replayed and identified by the same
    // digest regardless of which exporter decoded the board.
    let request_bytes = if config.routing_options != crate::model::RoutingOptions::default() {
        let bytes = serde_json::to_vec(&exp.input).map_err(|e| {
            (
                OperationStatus::InternalError,
                format!("cannot serialize routing options: {e}"),
                export_child.clone(),
            )
        })?;
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err((
                OperationStatus::AdmissionExceeded,
                "exported request exceeds byte limit".into(),
                export_child.clone(),
            ));
        }
        bytes
    } else {
        serialize_request_input(
            &exp.input,
            admitted.rules_bytes.is_some(),
            admitted.limits_bytes.is_some(),
        )
        .map_err(|(st, msg)| (st, msg, export_child.clone()))?
    };
    let staged_request = staging_dir.join("request.json");
    write_file_create_new(&staged_request, &request_bytes, 0o600).map_err(|e| {
        (
            OperationStatus::InternalError,
            format!("cannot write staged request.json: {e}"),
            export_child.clone(),
        )
    })?;
    let refill_mode = RefillMode::for_input(&exp.input);
    Ok(RustExportOutcome::Exported(RustExportStep {
        request_bytes,
        staged_request,
        published_table,
        refill_mode,
        child: export_child,
    }))
}

#[derive(Deserialize)]
struct PourFactsFailure {
    kind: String,
    #[serde(default)]
    pad: Option<String>,
    #[serde(default)]
    net_layer: Option<String>,
}

#[derive(Deserialize)]
struct PourFactsReport {
    passed: bool,
    #[serde(default)]
    preserved_prior: bool,
    #[serde(default)]
    failures: Vec<PourFactsFailure>,
}

mod pour;
mod stable_pour;
mod stitch;

#[allow(clippy::too_many_arguments)]
fn run_pour_facts_check(
    config: &OperationConfig,
    bridge_path: &Path,
    before_board: &Path,
    candidate_board: &Path,
    prior: Option<&Path>,
    output_path: &Path,
    deadline: Instant,
    stage_lease: Option<&std::process::ChildStdin>,
    prepared: &mut Option<pour::Prepared<'_>>,
) -> Result<ChildProcessRecord, (OperationStatus, String, Option<ChildProcessRecord>)> {
    let (outcome, output_path) = if let Some(worker) = prepared.take() {
        worker.finish(before_board, candidate_board)?
    } else {
        let args = pour::args(
            config,
            bridge_path,
            before_board,
            candidate_board,
            output_path,
            prior,
        );
        let outcome = run_bounded_child(
            &config.python,
            &args,
            deadline,
            config.max_child_output_bytes,
            stage_lease,
        );
        (outcome, output_path.to_path_buf())
    };
    if !outcome.succeeded() {
        let (st, msg) = parse_child_failure(&outcome, "pour_integrity");
        return Err((st, msg, Some(outcome.record)));
    }
    let bytes = read_bounded_regular(&output_path, MAX_REQUEST_BYTES, "pour-facts report")
        .map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                e.into_status().1,
                Some(outcome.record.clone()),
            )
        })?;
    let report: PourFactsReport = serde_json::from_slice(&bytes).map_err(|e| {
        (
            OperationStatus::ChildProcessError,
            format!("invalid pour-facts report: {e}"),
            Some(outcome.record.clone()),
        )
    })?;
    if !report.passed || (prior.is_some() && !report.preserved_prior) {
        let summary = report
            .failures
            .iter()
            .take(5)
            .map(|f| {
                format!(
                    "{}:{}",
                    f.kind,
                    f.pad
                        .as_deref()
                        .or(f.net_layer.as_deref())
                        .unwrap_or("unknown")
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err((
            OperationStatus::NativeValidationFailed,
            format!("pour_integrity failed: {summary}"),
            Some(outcome.record),
        ));
    }
    Ok(outcome.record)
}

fn build_refilled_copper(
    saved_board_bytes: &[u8],
    shift: [i64; 2],
    input: &Input,
    plan: &Output,
    introduced: &BTreeMap<String, usize>,
    opens: &[serde_json::Value],
) -> Result<Option<refill::RefilledCopper>, (OperationStatus, String)> {
    let mut thermals: Vec<serde_json::Value> = Vec::new();
    let mut nonthermal_count = 0usize;
    let mut isolated = BTreeMap::<String, usize>::new();
    for (key, count) in introduced {
        let parsed: serde_json::Value = serde_json::from_str(key).map_err(|e| {
            (
                OperationStatus::InternalError,
                format!("invalid DRC violation key: {e}"),
            )
        })?;
        if parsed.get("type").and_then(|v| v.as_str()) == Some("starved_thermal") {
            thermals.push(parsed);
        } else {
            nonthermal_count += *count;
            if let Some(id) = stitch::warning_zone(&parsed) {
                *isolated.entry(id.to_owned()).or_default() += *count;
            }
        }
    }
    let isolated = (!isolated.is_empty()
        && thermals.is_empty()
        && isolated.values().sum::<usize>() == nonthermal_count)
        .then_some(isolated);
    if opens.is_empty() && isolated.is_none() && (thermals.is_empty() || nonthermal_count > 0) {
        return Ok(None);
    }
    let data = export::extract_route_refill(saved_board_bytes, shift, input, plan)
        .map_err(format_error_to_op_status)?;
    let mut thermal_contacts = BTreeSet::new();
    if !thermals.is_empty() {
        let snap = export::parse_board_copper_snapshot(saved_board_bytes)
            .map_err(format_error_to_op_status)?;
        let zone_ids: BTreeSet<&str> = data.zones.keys().map(|s| s.as_str()).collect();
        let pad_ids: BTreeSet<&str> = snap.pads.iter().map(|p| p.id.as_str()).collect();
        for finding in thermals.iter().chain(opens.iter()) {
            let mut f_zones = Vec::new();
            let mut f_pads = Vec::new();
            if let Some(items) = finding.get("items").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(uid) = item.get("uuid").and_then(|v| v.as_str()) {
                        if zone_ids.contains(uid) {
                            f_zones.push(uid);
                        }
                        if pad_ids.contains(uid) {
                            f_pads.push(uid);
                        }
                    }
                }
            }
            for z in f_zones {
                for p in &f_pads {
                    thermal_contacts.insert((z.to_owned(), (*p).to_owned()));
                }
            }
        }
    }
    let islands = isolated.and_then(|expected| {
        export::isolated_fills(saved_board_bytes, shift, &data.zones, &expected)
    });
    Ok(Some(refill::RefilledCopper {
        islands,
        zones: data.zones,
        teardrops: data.teardrops,
        introduced_violations: nonthermal_count,
        native_detail: (nonthermal_count > 0).then(|| refill::diagnostic(introduced, opens.len())),
        thermal_contacts,
    }))
}

const ALTERNATE_BATCH: usize = 3;

fn copper_metric(plan: &Output) -> (usize, u128) {
    (
        plan.added_vias.len(),
        crate::generated_track_length_nm(plan),
    )
}

#[allow(clippy::too_many_arguments)]
fn try_adopt_portfolio_alternate(
    config: &OperationConfig,
    admitted: &AdmittedInputs,
    staging_dir: &Path,
    deadline: Instant,
    stage_lease: Option<&std::process::ChildStdin>,
    writer: &apply::CopperWriter<'_>,
    parsed_input: &Input,
    rules_input: &Input,
    eff_rules: &crate::rules::EffectiveRules,
    selected_names: Option<&BTreeSet<String>>,
    has_copper_zones: bool,
    needs_refill: bool,
    drc_pro_bytes: Option<&[u8]>,
    published_table: Option<&[u8]>,
    before_ref: &SavedBeforeDrc,
    prepared: &mut Option<pour::Prepared<'_>>,
    alternates: &[(String, Output)],
    better_than: Option<(usize, u128)>,
    route_output: &mut Output,
    staged_plan: &Path,
    result: &mut OperationResult,
) -> Result<Option<Vec<u8>>, (OperationStatus, String)> {
    if alternates.is_empty() {
        return Ok(None);
    }
    let before_opens =
        apply::extract_unconnected_pairs(&before_ref.report).map_err(format_error_to_op_status)?;
    let dest_name = config
        .output
        .file_name()
        .unwrap_or_else(|| OsStr::new("candidate.kicad_pcb"));
    let pub_dir = parent_dir_or_dot(&config.output);
    let partial_net_filter = !config.routing_options.net_filters.is_empty();

    struct Checked {
        started: Instant,
        alt_dir: PathBuf,
        temporary: PathBuf,
        centering_shift: [i64; 2],
        saved_candidate_bytes: Vec<u8>,
        after_report: apply::DrcReport,
        after_child: ChildProcessRecord,
    }
    let check = |alt_idx: usize,
                 sub_attempt: usize,
                 cand_out: &Output|
     -> Result<Option<Checked>, (OperationStatus, String)> {
        check_cancel_or_deadline(deadline)?;
        let t_alt = Instant::now();
        if export::verify_added_copper_sizes(
            rules_input,
            eff_rules,
            &cand_out.added_tracks,
            &cand_out.added_vias,
            &cand_out.diff_pairs,
        )
        .is_err()
        {
            return Ok(None);
        }
        let Ok(applied) = writer.apply(cand_out) else {
            return Ok(None);
        };
        let alt_dir = staging_dir.join(format!("apply-validate-alt-{alt_idx}-{sub_attempt}"));
        let after_dir = alt_dir.join("after");
        if fs::create_dir_all(&after_dir).is_err() {
            return Ok(None);
        }
        let temporary = after_dir.join(dest_name);
        if write_file_create_new(&temporary, &applied.bytes, 0o644).is_err() {
            return Ok(None);
        }
        let after_fp = match published_table {
            Some(pub_tbl) => match relocated_footprint_table(pub_tbl, pub_dir, Some(&after_dir)) {
                Ok(b) => Some(b),
                Err(_) => return Ok(None),
            },
            None => None,
        };
        if write_drc_sidecars(
            &temporary,
            drc_pro_bytes,
            admitted.dru_bytes.as_deref(),
            after_fp.as_deref(),
        )
        .is_err()
        {
            return Ok(None);
        }
        let (after_report, after_child) = match run_kicad_cli_drc(
            &temporary,
            &after_dir.join("after-drc.json"),
            needs_refill,
            None,
            deadline,
            config.max_child_output_bytes,
            stage_lease,
        ) {
            Ok(r) => r,
            Err((
                st @ (OperationStatus::Cancelled | OperationStatus::OperationTimeout),
                msg,
                _,
            )) => return Err((st, msg)),
            Err(_) => return Ok(None),
        };
        let saved_candidate_bytes = if needs_refill {
            let Ok(b) =
                read_bounded_regular(&temporary, MAX_CANDIDATE_BYTES, "refilled alternate board")
            else {
                return Ok(None);
            };
            if let Some(sel_names) = selected_names {
                if !matches!(
                    detect_unselected_teardrop_nets(&b, sel_names),
                    Ok(ref outside) if outside.is_empty()
                ) {
                    return Ok(None);
                }
            }
            b
        } else {
            applied.bytes
        };

        Ok(Some(Checked {
            started: t_alt,
            alt_dir,
            temporary,
            centering_shift: applied.centering_shift,
            saved_candidate_bytes,
            after_report,
            after_child,
        }))
    };

    // Independent first attempts use disjoint directories and the same
    // immutable reference. Bound the number of simultaneous KiCad processes
    // and consume results in portfolio order, regardless of completion order.
    // Repairs and publication remain ordered, including any pour comparison.
    let eligible: Vec<_> = alternates
        .iter()
        .enumerate()
        .filter(|(_, (_, out))| better_than.is_none_or(|limit| copper_metric(out) < limit))
        .collect();
    for batch in eligible.chunks(config.threads.clamp(1, ALTERNATE_BATCH)) {
        let attempts = thread::scope(|scope| {
            let rest: Vec<_> = batch[1..]
                .iter()
                .map(|&(i, (_, out))| {
                    let run = &check;
                    thread::Builder::new().spawn_scoped(scope, move || run(i, 0, out))
                })
                .collect();
            let (i, (_, out)) = batch[0];
            let mut results = vec![check(i, 0, out)];
            for (child, &(i, (_, out))) in rest.into_iter().zip(&batch[1..]) {
                results.push(match child {
                    Ok(h) => h.join().unwrap_or_else(|_| {
                        Err((
                            OperationStatus::InternalError,
                            "alternate DRC worker panicked".into(),
                        ))
                    }),
                    Err(_) => check(i, 0, out),
                });
            }
            results
        });
        for (&(alt_idx, (alt_name, alt_out)), first) in batch.iter().zip(attempts) {
            let mut cand_out = alt_out.clone();
            let mut request_alt_refill = better_than.is_none() && has_copper_zones;
            let mut first = Some(first);
            for sub_attempt in 0..2usize {
                check_cancel_or_deadline(deadline)?;
                let attempt = first
                    .take()
                    .unwrap_or_else(|| check(alt_idx, sub_attempt, &cand_out))?;
                let Some(Checked {
                    started: t_alt,
                    alt_dir,
                    temporary,
                    centering_shift,
                    saved_candidate_bytes,
                    after_report,
                    after_child,
                }) = attempt
                else {
                    break;
                };
                let introduced = apply::diff_violations(&before_ref.report, &after_report);
                let Ok(after_opens) = apply::extract_unconnected_pairs(&after_report) else {
                    break;
                };
                let conn_res = export::verify_saved_route(
                    &before_ref.board_bytes,
                    &saved_candidate_bytes,
                    &before_opens,
                    &after_opens,
                    selected_names,
                    parsed_input,
                    &cand_out,
                );
                let is_selected_open = matches!(
                    &conn_res,
                    Err(FormatError::NativeValidation(m))
                        if m.starts_with("native connectivity still has ") || m == "native DRC still reports open connections on selected nets"
                );
                // A rejected alternate has its own native grade. Preserve the
                // evidence before cleanup, including attempts that enter repair.
                if !introduced.is_empty() || conn_res.is_err() {
                    push_failed_phase(
                        result,
                        "native_alternate_drc",
                        t_alt.elapsed(),
                        format!(
                            "{alt_name} attempt {sub_attempt}, {}",
                            refill::diagnostic(&introduced, after_report.unconnected_items.len())
                        ),
                        None,
                    );
                }
                if request_alt_refill
                    && ((is_selected_open && !after_report.unconnected_items.is_empty())
                        || (conn_res.is_ok() && !introduced.is_empty()))
                {
                    if let Ok(Some(measured)) = build_refilled_copper(
                        &saved_candidate_bytes,
                        centering_shift,
                        parsed_input,
                        &cand_out,
                        &introduced,
                        &after_report.unconnected_items,
                    ) {
                        let t_rep = Instant::now();
                        if refill::repair_with_threads(
                            parsed_input.clone(),
                            measured,
                            &mut cand_out,
                            route_control(deadline),
                            config.threads,
                        )
                        .is_ok()
                        {
                            result.phases.push(PhaseRecord {
                                phase: "rust_refill_repair".into(),
                                status: "ok".into(),
                                elapsed_ms: t_rep.elapsed().as_millis() as u64,
                                detail: Some(format!("repaired portfolio alternate {alt_name}")),
                                child: None,
                            });
                            request_alt_refill = false;
                            continue;
                        }
                    }
                }
                if !introduced.is_empty() || conn_res.is_err() {
                    break;
                }
                let unconnected_bad = if partial_net_filter {
                    after_report.unconnected_items.len() > before_ref.report.unconnected_items.len()
                } else {
                    !after_report.unconnected_items.is_empty()
                };
                if unconnected_bad {
                    break;
                }
                if has_copper_zones {
                    match run_pour_facts_check(
                        config,
                        &admitted.bridge_path,
                        &before_ref.board_path,
                        &temporary,
                        None,
                        &alt_dir.join("pour-facts.json"),
                        deadline,
                        stage_lease,
                        prepared,
                    ) {
                        Ok(_) => {}
                        Err((
                            st @ (OperationStatus::Cancelled | OperationStatus::OperationTimeout),
                            msg,
                            _,
                        )) => return Err((st, msg)),
                        Err(_) => break,
                    }
                }
                *route_output = cand_out;
                result.winning_arm = Some(alt_name.clone());
                result.routing = Some(summarize_routing(route_output));
                if let Ok(plan_bytes) = serde_json::to_vec(route_output) {
                    let _ = fs::write(staged_plan, plan_bytes);
                }
                result.phases.push(PhaseRecord {
                    phase: "native_apply_validate".to_owned(),
                    status: "ok".to_owned(),
                    elapsed_ms: t_alt.elapsed().as_millis() as u64,
                    detail: Some(format!("selected portfolio alternate {alt_name}")),
                    child: Some(after_child),
                });
                return Ok(Some(saved_candidate_bytes));
            }
        }
    }
    Ok(None)
}

// Reserve one worker for the repair only when the eligible alternatives
// cannot use all the requested threads. A custom rule probe must stay
// paired with its own DRC invocation.
fn overlap_repair(threads: usize, has_probe: bool, eligible: usize) -> bool {
    !has_probe && eligible != 0 && threads > eligible.min(ALTERNATE_BATCH)
}

// Keep the alternate's board or error in priority order. When no alternate
// wins, return the entire repair check (including failures) for the ordinary
// validation path. A failed thread start leaves it to run synchronously.
fn prefer_with_repair<T: Send>(
    parallel: bool,
    prefer: impl FnOnce() -> Result<Option<Vec<u8>>, (OperationStatus, String)>,
    check: impl FnOnce(&AtomicBool) -> T + Send,
) -> Result<(Option<Vec<u8>>, Option<T>), (OperationStatus, String)> {
    if !parallel {
        return prefer().map(|alt| (alt, None));
    }
    let abandon = AtomicBool::new(false);
    thread::scope(|scope| {
        let Ok(worker) = thread::Builder::new().spawn_scoped(scope, || check(&abandon)) else {
            return prefer().map(|alt| (alt, None));
        };
        let outcome = prefer();
        if !matches!(outcome, Ok(None)) {
            abandon.store(true, Ordering::Release);
            let _ = worker.join();
            return outcome.map(|alt| (alt, None));
        }
        let checked = worker.join().map_err(|_| {
            (
                OperationStatus::InternalError,
                "repair DRC worker panicked".to_owned(),
            )
        })?;
        Ok((None, Some(checked)))
    })
}

#[allow(clippy::too_many_arguments)]
fn run_rust_apply_validate<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    mut prepared: Option<pour::Prepared<'scope>>,
    config: &OperationConfig,
    op_id: &str,
    admitted: &AdmittedInputs,
    staging_dir: &Path,
    deadline: Instant,
    stage_lease: Option<&'scope std::process::ChildStdin>,
    writer: &apply::CopperWriter<'_>,
    previous: Option<&[u8]>,
    req_sha: &str,
    published_table: Option<&[u8]>,
    route_output: &mut Output,
    alternates: &[(String, Output)],
    staged_plan: &Path,
    evidence: &mut ValidationEvidence,
    result: &mut OperationResult,
) -> Result<Vec<u8>, (OperationStatus, String)> {
    let saved_before_drc = &mut evidence.reference;
    let t_phase = Instant::now();
    let fail = |result: &mut OperationResult,
                t: Instant,
                status: OperationStatus,
                msg: String,
                child: Option<ChildProcessRecord>| {
        push_failed_phase(
            result,
            "native_apply_validate",
            t.elapsed(),
            msg.clone(),
            child,
        );
        Err((status, msg))
    };

    if let Some(pct) = config.pour_area_loss {
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return fail(
                result,
                t_phase,
                OperationStatus::UsageRefused,
                "pour area loss percentage must be finite and in 0..=100".to_owned(),
                None,
            );
        }
    }
    if let Some(spokes) = config.pour_min_spokes {
        if spokes > 16 {
            return fail(
                result,
                t_phase,
                OperationStatus::UsageRefused,
                "pour min spokes must be an integer in 0..=16".to_owned(),
                None,
            );
        }
    }
    if route_output.version != RESULT_VERSION
        || route_output.status != Status::Complete
        || route_output.request_sha256.as_deref() != Some(req_sha)
        || route_output.source_id != admitted.source_sha256
    {
        return fail(
            result,
            t_phase,
            OperationStatus::InternalError,
            "routing plan metadata does not match request or source".to_owned(),
            None,
        );
    }
    if !route_output.removed_track_ids.is_empty() {
        return fail(
            result,
            t_phase,
            OperationStatus::Unsupported,
            "this slice cannot remove input copper".to_owned(),
            None,
        );
    }
    let parsed_input = match writer.request() {
        Ok(input) => input,
        Err(err) => {
            let (st, msg) = format_error_to_op_status(err);
            return fail(result, t_phase, st, msg, None);
        }
    };
    let mut rules_input = parsed_input.clone();
    let eff_rules = match crate::rules::resolve_effective_rules(&mut rules_input) {
        Ok(r) => r,
        Err(f) => {
            return fail(
                result,
                t_phase,
                map_routing_status(f.status),
                f.reason,
                None,
            );
        }
    };
    if let Err(err) = export::verify_added_copper_sizes(
        &rules_input,
        &eff_rules,
        &route_output.added_tracks,
        &route_output.added_vias,
        &route_output.diff_pairs,
    ) {
        let (st, msg) = format_error_to_op_status(err);
        return fail(result, t_phase, st, msg, None);
    }

    let net_names: BTreeMap<u32, String> = parsed_input
        .nets
        .iter()
        .filter(|n| n.id != 0)
        .map(|n| (n.id, n.name.clone()))
        .collect();
    let selected_codes =
        match apply::selected_net_codes(&net_names, parsed_input.routing_options.as_ref()) {
            Ok(s) => s,
            Err(err) => {
                let (st, msg) = format_error_to_op_status(err);
                return fail(result, t_phase, st, msg, None);
            }
        };
    let selected_names: Option<BTreeSet<String>> = selected_codes.as_ref().map(|codes| {
        codes
            .iter()
            .filter_map(|c| net_names.get(c).cloned())
            .collect()
    });
    let drc_pro_bytes = match prepare_drc_pro_bytes(admitted.project_bytes.as_deref()) {
        Ok(b) => b,
        Err((st, msg)) => return fail(result, t_phase, st, msg, None),
    };
    let dest_name = config
        .output
        .file_name()
        .unwrap_or_else(|| OsStr::new("candidate.kicad_pcb"));
    let pub_dir = parent_dir_or_dot(&config.output);

    let mut applied = match writer.apply(route_output) {
        Ok(a) => a,
        Err(err) => {
            let (st, msg) = format_error_to_op_status(err);
            return fail(result, t_phase, st, msg, None);
        }
    };

    let refill = match writer.source_refill() {
        Ok(flags) => flags,
        Err(err) => {
            let (st, msg) = format_error_to_op_status(err);
            return fail(result, t_phase, st, msg, None);
        }
    };
    let has_copper_zones = refill.copper_zones;
    let has_teardrops = refill.teardrops;
    let needs_refill = refill.needed();

    let stage_candidate = |dir: &Path, bytes: &[u8]| -> Result<(), (OperationStatus, String)> {
        fs::create_dir_all(dir).map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                format!("cannot create apply DRC directory: {e}"),
            )
        })?;
        let temporary = dir.join(dest_name);
        write_file_create_new(&temporary, bytes, 0o644).map_err(|e| {
            (
                OperationStatus::ChildProcessError,
                format!("cannot write candidate DRC board: {e}"),
            )
        })?;
        let after_fp = published_table
            .map(|table| relocated_footprint_table(table, pub_dir, Some(dir)))
            .transpose()
            .map_err(format_error_to_op_status)?;
        write_drc_sidecars(
            &temporary,
            drc_pro_bytes.as_deref(),
            admitted.dru_bytes.as_deref(),
            after_fp.as_deref(),
        )
    };
    // Both the first choice and a portfolio alternate must retain the
    // original pad layers. Publish the staged representation only after
    // an independent KiCad refill reproduces the exact board already
    // checked for connectivity, rule compliance and pour integrity.
    let finish = |saved: Vec<u8>, before: &SavedBeforeDrc, result: &mut OperationResult| {
        if !needs_refill || parsed_input.layers.len() != 2 || parsed_input.holes.is_empty() {
            return Ok(saved);
        }
        let started = Instant::now();
        let invalid = OperationStatus::NativeValidationFailed;
        let proposal = match outer_pads::propose(&admitted.source_bytes, &saved) {
            Ok(None) => return Ok(saved),
            Ok(Some(bytes)) if bytes.len() <= MAX_CANDIDATE_BYTES => bytes,
            Ok(Some(_)) => {
                return fail(
                    result,
                    started,
                    invalid,
                    "outer-layer proposal exceeds candidate size limit".into(),
                    None,
                )
            }
            Err(msg) => return fail(result, started, invalid, msg.into(), None),
        };
        let dir = staging_dir.join("outer-pads");
        if let Err((status, msg)) = stage_candidate(&dir, &proposal) {
            return fail(result, started, status, msg, None);
        }
        let board = dir.join(dest_name);
        let (report, child) = match run_kicad_cli_drc(
            &board,
            &staging_dir.join("outer-pads-drc.json"),
            true,
            None,
            deadline,
            config.max_child_output_bytes,
            stage_lease,
        ) {
            Ok(check) => check,
            Err((status, msg, child)) => return fail(result, started, status, msg, child),
        };
        let roundtrip =
            match read_bounded_regular(&board, MAX_CANDIDATE_BYTES, "outer-layer refill") {
                Ok(bytes) => bytes,
                Err(error) => {
                    let (status, msg) = error.into_status();
                    return fail(result, started, status, msg, Some(child));
                }
            };
        if let Err(err) = outer_pads::verify(
            &proposal,
            &saved,
            &roundtrip,
            before,
            &report,
            selected_names.as_ref(),
        ) {
            let (status, msg) = format_error_to_op_status(err);
            return fail(result, started, status, msg, Some(child));
        }
        result.phases.push(PhaseRecord {
            phase: "native_apply_validate".into(),
            status: "ok".into(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: Some(
                "verified original outer-layer pads by byte-identical native refill".into(),
            ),
            child: Some(child),
        });
        Ok(proposal)
    };
    // An optional shortcut gets the normal original-board checks plus
    // a separate comparison with the last successful native save. It may
    // neither trigger a new search nor prune another generated branch.
    let prior_board = if let Some(saved) = previous {
        let dir = staging_dir.join("validated");
        stage_candidate(&dir, saved)?;
        Some(dir.join(dest_name))
    } else {
        None
    };
    let mut early_drc = None;
    let mut request_refill = has_copper_zones && prior_board.is_none();
    let mut check_migration = needs_refill && config.routing_options.net_filters.is_empty();
    let mut regrade: Option<outer_pads::Regrade> = None;
    let mut convert_draft = prior_board.is_some();
    let mut attempt = 0usize;
    loop {
        // Subsequent drafts already have a refilled source for verifying
        // legacy field conversion. Stage the stable IDs before DRC when
        // possible. The normal post-save check is still mandatory.
        if convert_draft && check_migration && !has_teardrops && admitted.dru_bytes.is_none() {
            let before = saved_before_drc
                .as_ref()
                .expect("verified native reference");
            let t_upgrade = Instant::now();
            let stage = || {
                // Never use sidecars written by the upgrade for DRC.
                let dir = staging_dir.join("repair-upgrade");
                stage_candidate(&dir, &applied.bytes)?;
                Ok(dir.join(dest_name))
            };
            match upgrade_legacy_repair(
                &admitted.source_bytes,
                before,
                route_output,
                &applied.bytes,
                &net_names,
                stage,
                deadline,
                config.max_child_output_bytes,
                stage_lease,
                result,
            ) {
                Ok(Some(bytes)) => applied.bytes = bytes,
                Ok(None) => {}
                Err((st, msg, child)) => return fail(result, t_upgrade, st, msg, child),
            }
        }
        convert_draft = false;
        let (t_apply, early_report) = early_drc.take().map_or_else(
            || {
                (
                    evidence.apply_started.take().unwrap_or_else(Instant::now),
                    None,
                )
            },
            |(time, report)| (time, Some(report)),
        );
        if let Err((st, msg)) = check_cancel_or_deadline(deadline) {
            return fail(result, t_apply, st, msg, None);
        }
        let attempt_dir = staging_dir.join(format!("apply-validate-{attempt}"));
        let after_dir = attempt_dir.join("after");
        let temporary = after_dir.join(dest_name);
        // Re-serialize the complete plan above, including every admission
        // check. Only the first, byte-identical proposal can consume an
        // earlier KiCad check. Repairs, relocated tables and rule probes
        // continue through an independent CLI invocation.
        let prior = evidence.checked.take().filter(|c| {
            attempt == 0
                && admitted.footprint_table.is_none()
                && published_table.is_none()
                && admitted.dru_bytes.is_none()
                && c.matches(
                    dest_name,
                    &applied.bytes,
                    drc_pro_bytes.as_deref(),
                    needs_refill,
                )
        });
        let mut detail = prior.as_ref().map(|c| c.detail.to_owned());
        if let Some(check) = regrade {
            detail = Some(check.detail().into());
        }
        let checked = match prior.map(|c| c.result).transpose() {
            Ok(Some(mut check)) => {
                if let Some(saved) = check.reference.take() {
                    *saved_before_drc = Some(saved);
                }
                if saved_before_drc.is_none() || check.filled.is_some() != needs_refill {
                    return fail(
                        result,
                        t_apply,
                        OperationStatus::InternalError,
                        "incomplete earlier DRC evidence".into(),
                        None,
                    );
                }
                Some(check)
            }
            Ok(None) => None,
            Err((st, msg, child)) => return fail(result, t_apply, st, msg, child),
        };
        let reused = checked.is_some();
        let staged_bytes = checked
            .as_ref()
            .and_then(|c| c.filled.as_ref())
            .unwrap_or(&applied.bytes);
        if early_report.is_none() {
            if let Err((st, msg)) = stage_candidate(&after_dir, staged_bytes) {
                return fail(result, t_apply, st, msg, None);
            }
        }
        let probe_setup = if let Some(dru) = admitted.dru_bytes.as_deref() {
            let probe =
                match apply::generate_dru_probe(&applied.bytes, dru, &format!("{op_id}-{attempt}"))
                {
                    Ok(p) => p,
                    Err(err) => {
                        let (st, msg) = format_error_to_op_status(err);
                        return fail(result, t_apply, st, msg, None);
                    }
                };
            let probe_dir = attempt_dir.join("dru-probe");
            if let Err(e) = fs::create_dir_all(&probe_dir) {
                return fail(
                    result,
                    t_apply,
                    OperationStatus::ChildProcessError,
                    format!("cannot create dru probe directory: {e}"),
                    None,
                );
            }
            let probe_board = probe_dir.join(dest_name);
            if let Err(e) = write_file_create_new(&probe_board, &probe.board_bytes, 0o644) {
                return fail(
                    result,
                    t_apply,
                    OperationStatus::ChildProcessError,
                    format!("cannot write dru probe board: {e}"),
                    None,
                );
            }
            let probe_fp = if let Some(pub_tbl) = published_table {
                match relocated_footprint_table(pub_tbl, pub_dir, Some(&probe_dir)) {
                    Ok(b) => Some(b),
                    Err(err) => {
                        let (st, msg) = format_error_to_op_status(err);
                        return fail(result, t_apply, st, msg, None);
                    }
                }
            } else {
                None
            };
            if let Err((st, msg)) = write_drc_sidecars(
                &probe_board,
                drc_pro_bytes.as_deref(),
                Some(&probe.dru_bytes),
                probe_fp.as_deref(),
            ) {
                return fail(result, t_apply, st, msg, None);
            }
            let probe_report_path = probe_dir.join("rules.json");
            Some((probe, probe_board, probe_report_path))
        } else {
            None
        };

        let after_report_path = after_dir.join("after-drc.json");
        let need_before = saved_before_drc.is_none();
        let before_dir = attempt_dir.join("before");
        if attempt == 0
            && has_copper_zones
            && config.threads >= 2
            && prepared.is_none()
            && !saved_before_drc
                .as_ref()
                .and_then(|s| s.simple_pours.as_ref())
                .is_some_and(|reference| reference.likely_unchanged(route_output))
        {
            let before_path = saved_before_drc.as_ref().map_or_else(
                || {
                    before_dir.join(
                        admitted
                            .source_path
                            .file_name()
                            .unwrap_or_else(|| OsStr::new("source.kicad_pcb")),
                    )
                },
                |saved| saved.board_path.clone(),
            );
            prepared = pour::Prepared::start(
                scope,
                config,
                &admitted.bridge_path,
                before_path,
                prior_board.as_deref(),
                staging_dir,
                deadline,
                stage_lease,
            );
            if !need_before {
                if let Some(worker) = &mut prepared {
                    worker.ready();
                }
            }
        }
        let run_parallel = config.threads >= 2
            && (u8::from(need_before) + 1 + u8::from(probe_setup.is_some())) >= 2;

        let mut before_res = None;
        let mut probe_res = None;
        let mut measured_bytes = None;
        let after_res = if let Some(report) = early_report {
            debug_assert!(attempt > 0 && !need_before && probe_setup.is_none() && !reused);
            report
        } else if let Some(c) = checked {
            measured_bytes = c.filled;
            Ok((c.report, c.child))
        } else if run_parallel {
            std::thread::scope(|s| {
                let b_handle = if need_before {
                    Some(s.spawn(|| {
                        let saved = prepare_before_drc_in_dir(
                            &before_dir,
                            admitted,
                            drc_pro_bytes.as_deref(),
                            needs_refill,
                            None,
                            deadline,
                            config.max_child_output_bytes,
                            stage_lease,
                        )?;
                        if let Some(worker) = &mut prepared {
                            worker.ready();
                        }
                        Ok(saved)
                    }))
                } else {
                    None
                };
                let p_handle = probe_setup.as_ref().map(|(_, p_board, p_rep)| {
                    s.spawn(move || {
                        run_kicad_cli_drc(
                            p_board,
                            p_rep,
                            false,
                            None,
                            deadline,
                            config.max_child_output_bytes,
                            stage_lease,
                        )
                    })
                });
                let a_res = run_kicad_cli_drc(
                    &temporary,
                    &after_report_path,
                    needs_refill,
                    None,
                    deadline,
                    config.max_child_output_bytes,
                    stage_lease,
                );
                if let Some(h) = b_handle {
                    before_res = Some(h.join().unwrap_or_else(|_| {
                        Err((
                            OperationStatus::InternalError,
                            "before DRC worker panicked".to_owned(),
                            None,
                        ))
                    }));
                }
                if let Some(h) = p_handle {
                    probe_res = Some(h.join().unwrap_or_else(|_| {
                        Err((
                            OperationStatus::InternalError,
                            "dru probe DRC worker panicked".to_owned(),
                            None,
                        ))
                    }));
                }
                a_res
            })
        } else {
            if need_before {
                before_res = Some(prepare_before_drc_in_dir(
                    &before_dir,
                    admitted,
                    drc_pro_bytes.as_deref(),
                    needs_refill,
                    None,
                    deadline,
                    config.max_child_output_bytes,
                    stage_lease,
                ));
            }
            if let Some((_, p_board, p_rep)) = &probe_setup {
                probe_res = Some(run_kicad_cli_drc(
                    p_board,
                    p_rep,
                    false,
                    None,
                    deadline,
                    config.max_child_output_bytes,
                    stage_lease,
                ));
            }
            run_kicad_cli_drc(
                &temporary,
                &after_report_path,
                needs_refill,
                None,
                deadline,
                config.max_child_output_bytes,
                stage_lease,
            )
        };

        if let Some(res) = before_res {
            match res {
                Ok(saved) => {
                    *saved_before_drc = Some(saved);
                }
                Err((st, msg, child)) => return fail(result, t_apply, st, msg, child),
            }
        }
        if let (Some((probe, _, _)), Some(res)) = (&probe_setup, probe_res) {
            let (probe_report, probe_child) = match res {
                Ok(r) => r,
                Err((st, msg, child)) => return fail(result, t_apply, st, msg, child),
            };
            if let Err(err) = apply::verify_dru_probe_report(
                &probe_report,
                &probe.marker,
                &probe.probe_track_uuid,
            ) {
                let (st, msg) = format_error_to_op_status(err);
                return fail(result, t_apply, st, msg, Some(probe_child));
            }
        }
        let (after_report, after_child) = match after_res {
            Ok(r) => r,
            Err((st, msg, child)) => return fail(result, t_apply, st, msg, child),
        };
        let saved_candidate_bytes = if let Some(bytes) = measured_bytes {
            bytes
        } else if needs_refill {
            match read_bounded_regular(&temporary, MAX_CANDIDATE_BYTES, "refilled candidate board")
            {
                Ok(b) => b,
                Err(e) => {
                    let (st, msg) = e.into_status();
                    return fail(result, t_apply, st, msg, Some(after_child));
                }
            }
        } else {
            applied.bytes.clone()
        };
        let mut next_check = match regrade {
            Some(check) => match check.check(&applied.bytes, &saved_candidate_bytes) {
                Ok(next) => next,
                Err(msg) => {
                    return fail(
                        result,
                        t_apply,
                        OperationStatus::NativeValidationFailed,
                        msg.into(),
                        Some(after_child),
                    )
                }
            },
            None => None,
        };
        if needs_refill {
            if let Some(sel_names) = selected_names.as_ref() {
                match detect_unselected_teardrop_nets(&saved_candidate_bytes, sel_names) {
                    Ok(outside) if !outside.is_empty() => {
                        return fail(
                            result,
                            t_apply,
                            OperationStatus::NativeValidationFailed,
                            format!(
                                "native refill added teardrop copper outside the --nets selection: {}",
                                outside.join(", ")
                            ),
                            Some(after_child),
                        );
                    }
                    Ok(_) => {}
                    Err((st, msg)) => {
                        return fail(result, t_apply, st, msg, Some(after_child));
                    }
                }
            }
        }

        let before_ref = saved_before_drc.as_ref().expect("before DRC computed");
        let introduced = apply::diff_violations(&before_ref.report, &after_report);
        let before_opens = match apply::extract_unconnected_pairs(&before_ref.report) {
            Ok(p) => p,
            Err(err) => {
                let (st, msg) = format_error_to_op_status(err);
                return fail(result, t_apply, st, msg, Some(after_child));
            }
        };
        let after_opens = match apply::extract_unconnected_pairs(&after_report) {
            Ok(p) => p,
            Err(err) => {
                let (st, msg) = format_error_to_op_status(err);
                return fail(result, t_apply, st, msg, Some(after_child));
            }
        };
        let conn_res = export::verify_saved_route(
            &before_ref.board_bytes,
            &saved_candidate_bytes,
            &before_opens,
            &after_opens,
            selected_names.as_ref(),
            parsed_input,
            route_output,
        );

        let is_selected_open = matches!(
            &conn_res,
            Err(FormatError::NativeValidation(m))
                if m.starts_with("native connectivity still has ") || m == "native DRC still reports open connections on selected nets"
        );
        // A dangling generated branch can prevent refill repair from
        // starting. Give the revised plan its own saved board and DRC.
        if prior_board.is_none() && attempt == 0 && (conn_res.is_ok() || is_selected_open) {
            if let Some(id) = dangling::prune_branch(parsed_input, route_output, &introduced) {
                push_failed_phase(
                    result,
                    "native_apply_validate",
                    t_apply.elapsed(),
                    format!("track_dangling on generated branch {id}, retrying without it"),
                    Some(after_child),
                );
                result.routing = Some(summarize_routing(route_output));
                let started = Instant::now();
                applied = match writer.apply(route_output) {
                    Ok(a) => a,
                    Err(err) => {
                        let (st, msg) = format_error_to_op_status(err);
                        return fail(result, started, st, msg, None);
                    }
                };
                attempt += 1;
                continue;
            }
        }
        let wants_refill_feedback = request_refill
            && has_copper_zones
            && ((is_selected_open && !after_report.unconnected_items.is_empty())
                || (conn_res.is_ok() && !introduced.is_empty()));
        if wants_refill_feedback {
            let refilled_opt = build_refilled_copper(
                &saved_candidate_bytes,
                applied.centering_shift,
                parsed_input,
                route_output,
                &introduced,
                &after_report.unconnected_items,
            );
            if let Ok(Some(measured)) = refilled_opt {
                let err_msg = match &conn_res {
                    Err(err) => format_error_to_op_status(err.clone()).1,
                    Ok(()) => "candidate introduces native DRC violations after refill".to_owned(),
                };
                push_failed_phase(
                    result,
                    "native_apply_validate",
                    t_apply.elapsed(),
                    err_msg,
                    Some(after_child),
                );
                if let Err((st, msg)) = check_cancel_or_deadline(deadline) {
                    return Err((st, msg));
                }
                let t_repair = Instant::now();
                let repair_res = refill::repair_with_threads(
                    parsed_input.clone(),
                    measured,
                    route_output,
                    route_control(deadline),
                    config.threads,
                );
                result.routing = Some(summarize_routing(route_output));
                if let Err((st, msg)) = repair_res {
                    push_failed_phase(
                        result,
                        "rust_refill_repair",
                        t_repair.elapsed(),
                        msg.clone(),
                        None,
                    );
                    if let Some(alt_bytes) = try_adopt_portfolio_alternate(
                        config,
                        admitted,
                        staging_dir,
                        deadline,
                        stage_lease,
                        writer,
                        parsed_input,
                        &rules_input,
                        &eff_rules,
                        selected_names.as_ref(),
                        has_copper_zones,
                        needs_refill,
                        drc_pro_bytes.as_deref(),
                        published_table,
                        before_ref,
                        &mut prepared,
                        alternates,
                        None,
                        route_output,
                        staged_plan,
                        result,
                    )? {
                        return finish(alt_bytes, before_ref, result);
                    }
                    return Err((st, msg));
                }
                applied = match writer.apply(route_output) {
                    Ok(a) => a,
                    Err(err) => {
                        let (st, msg) = format_error_to_op_status(err);
                        push_failed_phase(
                            result,
                            "rust_refill_repair",
                            t_repair.elapsed(),
                            msg.clone(),
                            None,
                        );
                        return Err((st, msg));
                    }
                };
                result.phases.push(PhaseRecord {
                    phase: "rust_refill_repair".into(),
                    status: "ok".into(),
                    elapsed_ms: t_repair.elapsed().as_millis() as u64,
                    detail: None,
                    child: None,
                });
                let repaired_metric = copper_metric(route_output);
                let prefer = || {
                    try_adopt_portfolio_alternate(
                        config,
                        admitted,
                        staging_dir,
                        deadline,
                        stage_lease,
                        writer,
                        parsed_input,
                        &rules_input,
                        &eff_rules,
                        selected_names.as_ref(),
                        has_copper_zones,
                        needs_refill,
                        drc_pro_bytes.as_deref(),
                        published_table,
                        before_ref,
                        &mut prepared,
                        alternates,
                        Some(repaired_metric),
                        route_output,
                        staged_plan,
                        result,
                    )
                };
                // This proposal is final for the repair. Check its own
                // bytes and sidecars once, in the next attempt's directory.
                let parallel = overlap_repair(
                    config.threads,
                    admitted.dru_bytes.is_some(),
                    alternates
                        .iter()
                        .filter(|(_, alt)| copper_metric(alt) < repaired_metric)
                        .take(ALTERNATE_BATCH)
                        .count(),
                );
                let after = staging_dir
                    .join(format!("apply-validate-{}", attempt + 1))
                    .join("after");
                let check = |abandon: &AtomicBool| {
                    let started = Instant::now();
                    let report = stage_candidate(&after, &applied.bytes)
                        .map_err(|(st, msg)| (st, msg, None))
                        .and_then(|()| {
                            run_kicad_cli_drc(
                                &after.join(dest_name),
                                &after.join("after-drc.json"),
                                needs_refill,
                                Some(abandon),
                                deadline,
                                config.max_child_output_bytes,
                                stage_lease,
                            )
                        });
                    (started, report)
                };
                let (alternate, checked) = prefer_with_repair(parallel, prefer, check)?;
                if let Some(alt_bytes) = alternate {
                    return finish(alt_bytes, before_ref, result);
                }
                // A parallel check can only be used with its exact input.
                convert_draft = checked.is_none();
                early_drc = checked;
                request_refill = false;
                attempt += 1;
                continue;
            }
        }

        let validation_err: Option<(OperationStatus, String, Option<ChildProcessRecord>)> =
            if let Err(err) = conn_res {
                let (st, msg) = format_error_to_op_status(err);
                Some((st, msg, Some(after_child.clone())))
            } else if !introduced.is_empty() {
                let summary = refill::diagnostic(&introduced, after_report.unconnected_items.len());
                Some((
                    OperationStatus::NativeValidationFailed,
                    format!("candidate introduces native DRC violations: {summary}"),
                    Some(after_child.clone()),
                ))
            } else {
                let partial_net_filter = !config.routing_options.net_filters.is_empty();
                let unconnected_bad = if partial_net_filter {
                    after_report.unconnected_items.len() > before_ref.report.unconnected_items.len()
                } else {
                    !after_report.unconnected_items.is_empty()
                };
                if unconnected_bad {
                    Some((
                        OperationStatus::NativeValidationFailed,
                        "candidate still has unconnected items after native DRC".to_owned(),
                        Some(after_child.clone()),
                    ))
                } else if let Some(bytes) = check_migration
                    .then(|| {
                        legacy_fields::stable_fields(&admitted.source_bytes, &saved_candidate_bytes)
                    })
                    .flatten()
                {
                    // Never edit an accepted board. Stage KiCad's migration
                    // as a fresh candidate, with its own refill, DRC and
                    // connectivity checks before checking pour contacts.
                    result.phases.push(PhaseRecord {
                        phase: "native_apply_validate".to_owned(),
                        status: "ok".to_owned(),
                        elapsed_ms: t_apply.elapsed().as_millis() as u64,
                        detail: Some("rechecking migrated footprint field IDs".to_owned()),
                        child: Some(after_child),
                    });
                    applied.bytes = bytes;
                    request_refill = false;
                    check_migration = false;
                    attempt += 1;
                    continue;
                } else if has_copper_zones
                    && prior_board.is_none()
                    && prepared.is_none()
                    && before_ref.simple_pours.as_ref().is_some_and(|reference| {
                        reference.preserved(
                            &before_ref.board_bytes,
                            &saved_candidate_bytes,
                            after_report
                                .raw
                                .get("kicad_version")
                                .and_then(|v| v.as_str()),
                        )
                    })
                {
                    check_cancel_or_deadline(deadline)?;
                    let proof = "verified unchanged pour contacts from both native refills";
                    detail = Some(match detail {
                        Some(prior) => format!("{prior}, {proof}"),
                        None => proof.to_owned(),
                    });
                    None
                } else if has_copper_zones {
                    let pour_report_path = attempt_dir.join("pour-facts.json");
                    run_pour_facts_check(
                        config,
                        &admitted.bridge_path,
                        &before_ref.board_path,
                        &temporary,
                        prior_board.as_deref(),
                        &pour_report_path,
                        deadline,
                        stage_lease,
                        &mut prepared,
                    )
                    .err()
                    .map(|(st, msg, child)| (st, msg, child.or_else(|| Some(after_child.clone()))))
                } else {
                    None
                }
            };

        if let Some((st, msg, child)) = validation_err {
            push_failed_phase(
                result,
                "native_apply_validate",
                t_apply.elapsed(),
                msg.clone(),
                child,
            );
            if !matches!(
                st,
                OperationStatus::Cancelled | OperationStatus::OperationTimeout
            ) {
                if let Some(alt_bytes) = try_adopt_portfolio_alternate(
                    config,
                    admitted,
                    staging_dir,
                    deadline,
                    stage_lease,
                    writer,
                    parsed_input,
                    &rules_input,
                    &eff_rules,
                    selected_names.as_ref(),
                    has_copper_zones,
                    needs_refill,
                    drc_pro_bytes.as_deref(),
                    published_table,
                    before_ref,
                    &mut prepared,
                    alternates,
                    None,
                    route_output,
                    staged_plan,
                    result,
                )? {
                    return finish(alt_bytes, before_ref, result);
                }
            }
            return Err((st, msg));
        }

        result.phases.push(PhaseRecord {
            phase: "native_apply_validate".to_owned(),
            status: "ok".to_owned(),
            elapsed_ms: t_apply.elapsed().as_millis() as u64,
            detail,
            child: Some(after_child),
        });
        if regrade.is_none()
            && has_copper_zones
            && !has_teardrops
            && parsed_input.layers.len() == 2
            && !parsed_input.holes.is_empty()
            && selected_names.is_none()
            && outer_pads::migrating_route_order(&admitted.source_bytes, &saved_candidate_bytes)
        {
            next_check = Some(outer_pads::Regrade::NetOrder);
        }
        if next_check.is_some() {
            // Use the last graded save unchanged. No early DRC, repair or
            // new search is eligible for this independent validation pass.
            regrade = next_check;
            applied.bytes = saved_candidate_bytes;
            request_refill = false;
            check_migration = false;
            attempt += 1;
            continue;
        }
        return finish(saved_candidate_bytes, before_ref, result);
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_staged_phases(
    config: &OperationConfig,
    op_id: &str,
    deadline: Instant,
    admitted: &AdmittedInputs,
    staging_dir: &Path,
    stage_lease: Option<&std::process::ChildStdin>,
    staged_source: &Path,
    staged_rules: Option<&Path>,
    staged_project: Option<&Path>,
    staged_limits: Option<&Path>,
    result: &mut OperationResult,
    hooks: &mut Option<CommitHooks<'_>>,
) -> Result<(), (OperationStatus, String)> {
    // Phase 3: native_export
    if let Err(err) = check_cancel_or_deadline(deadline) {
        push_failed_phase(result, "native_export", Duration::ZERO, err.1.clone(), None);
        return Err(err);
    }
    let output_table = staging_dir.join("publish-fp-lib-table");
    let footprint_options: Vec<OsString> = if admitted.footprint_table.is_some() {
        vec![
            "--footprint-publication".into(),
            parent_dir_or_dot(&admitted.source_path)
                .as_os_str()
                .to_owned(),
            parent_dir_or_dot(&config.output).as_os_str().to_owned(),
            output_table.as_os_str().to_owned(),
        ]
    } else {
        Vec::new()
    };
    if config.bridge_mode == BridgeMode::Rust && !admitted.bridge_is_stock {
        let msg = "--bridge-mode rust cannot be used with a non-stock --native-bridge".to_owned();
        push_failed_phase(result, "native_export", Duration::ZERO, msg.clone(), None);
        return Err((OperationStatus::UsageRefused, msg));
    }
    let use_rust_bridge = admitted.bridge_is_stock && config.bridge_mode != BridgeMode::Python;
    let mut saved_before_drc: Option<SavedBeforeDrc> = None;
    let mut run_python_export = !use_rust_bridge;
    let mut prepare_reference = false;

    let (mut staged_request, mut request_bytes, mut published_table, mut refill_mode) =
        if use_rust_bridge {
            let t_exp = Instant::now();
            match run_rust_export(
                config,
                admitted,
                staging_dir,
                deadline,
                stage_lease,
                &mut saved_before_drc,
            ) {
                Ok(RustExportOutcome::Exported(step)) => {
                    result.export_backend = Some("rust".to_owned());
                    result.export_fallback_reason = None;
                    result.phases.push(PhaseRecord {
                        phase: "native_export".to_owned(),
                        status: "ok".to_owned(),
                        elapsed_ms: t_exp.elapsed().as_millis() as u64,
                        detail: None,
                        child: step.child,
                    });
                    (
                        step.staged_request,
                        step.request_bytes,
                        step.published_table,
                        step.refill_mode,
                    )
                }
                Ok(RustExportOutcome::Fallback {
                    reason,
                    detail,
                    has_copper_zones,
                }) => {
                    if config.bridge_mode == BridgeMode::Rust {
                        push_failed_phase(
                            result,
                            "native_export",
                            t_exp.elapsed(),
                            detail.clone(),
                            None,
                        );
                        return Err((OperationStatus::Unsupported, detail));
                    }
                    result.export_fallback_reason = Some(reason.as_str().to_owned());
                    run_python_export = true;
                    prepare_reference =
                        has_copper_zones && saved_before_drc.is_none() && config.threads >= 2;
                    (PathBuf::new(), Vec::new(), None, RefillMode::NoZones)
                }
                Err((st, msg, child)) => {
                    push_failed_phase(result, "native_export", t_exp.elapsed(), msg.clone(), child);
                    return Err((st, msg));
                }
            }
        } else {
            (PathBuf::new(), Vec::new(), None, RefillMode::NoZones)
        };

    if run_python_export {
        result.export_backend = Some("python".to_owned());
        let py_request = staging_dir.join("request.json");
        let mut export_args: Vec<OsString> = vec![
            "-B".into(),
            admitted.bridge_path.as_os_str().to_os_string(),
            "export".into(),
            staged_source.as_os_str().to_os_string(),
            py_request.as_os_str().to_os_string(),
            "--max-expansions".into(),
            config.max_expansions.to_string().into(),
            "--original-source".into(),
            config.source.as_os_str().to_os_string(),
        ];
        export_args.extend_from_slice(&footprint_options);
        if let Some(rp) = staged_rules {
            export_args.push("--rules".into());
            export_args.push(rp.as_os_str().to_os_string());
        }
        if let Some(pp) = staged_project {
            if config.project.is_some() {
                export_args.push("--project".into());
                export_args.push(pp.as_os_str().to_os_string());
            }
        }
        if let Some(lp) = staged_limits {
            export_args.push("--limits".into());
            export_args.push(lp.as_os_str().to_os_string());
        }
        let t_exp = Instant::now();
        // A stock fallback reads the original snapshot. Its separate source
        // DRC can run in a private directory while pcbnew imports that same
        // snapshot. A failed exporter cancels only the speculative child.
        let abandoned = AtomicBool::new(false);
        let check_reference = || {
            let start = Instant::now();
            let saved = prepare_drc_pro_bytes(admitted.project_bytes.as_deref())
                .map_err(|(st, msg)| (st, msg, None))
                .and_then(|pro| {
                    prepare_before_drc_in_dir(
                        &staging_dir.join("before-drc"),
                        admitted,
                        pro.as_deref(),
                        true,
                        Some(&abandoned),
                        deadline,
                        config.max_child_output_bytes,
                        stage_lease,
                    )
                });
            (start.elapsed(), saved)
        };
        let (exp_outcome, export_time, reference) = thread::scope(|s| {
            // If thread creation fails, the normal validation phase still
            // needs the reference and will prepare it synchronously.
            let handle = if prepare_reference {
                thread::Builder::new().spawn_scoped(s, check_reference).ok()
            } else {
                None
            };
            let outcome = run_bounded_child(
                &config.python,
                &export_args,
                deadline,
                config.max_child_output_bytes,
                stage_lease,
            );
            let export_time = t_exp.elapsed();
            if !outcome.succeeded() {
                abandoned.store(true, Ordering::Release);
            }
            let reference = handle.map(|h| {
                h.join().unwrap_or_else(|_| {
                    (
                        t_exp.elapsed(),
                        Err((
                            OperationStatus::InternalError,
                            "source DRC worker panicked".to_owned(),
                            None,
                        )),
                    )
                })
            });
            (outcome, export_time, reference)
        });
        if !exp_outcome.succeeded() {
            let (st, msg) = parse_child_failure(&exp_outcome, "native_export");
            result.phases.push(PhaseRecord {
                phase: "native_export".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: export_time.as_millis() as u64,
                detail: Some(msg.clone()),
                child: Some(exp_outcome.record),
            });
            return Err((st, msg));
        }
        if let Err(msg) = verify_regular_non_symlink(&py_request, "exported request.json") {
            let m = format!("native_export did not produce a valid request artifact: {msg}");
            result.phases.push(PhaseRecord {
                phase: "native_export".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: export_time.as_millis() as u64,
                detail: Some(m.clone()),
                child: Some(exp_outcome.record),
            });
            return Err((OperationStatus::ChildProcessError, m));
        }
        let py_pub_table = if admitted.footprint_table.is_some() {
            let table: Result<Vec<u8>, (OperationStatus, String)> = (|| {
                let label = "prepared footprint library table";
                verify_regular_non_symlink(&output_table, label)
                    .map_err(|message| (OperationStatus::ChildProcessError, message))?;
                let bytes = read_bounded_regular(&output_table, MAX_REQUEST_BYTES, label)
                    .map_err(|e| (OperationStatus::ChildProcessError, e.into_status().1))?;
                companions::inspect(
                    &config.output,
                    admitted.project_bytes.as_deref(),
                    admitted.dru_bytes.as_deref(),
                    Some(&bytes),
                    admitted.destination_companions,
                )
                .map_err(|message| (OperationStatus::PublicationRefused, message))?;
                Ok(bytes)
            })();
            match table {
                Ok(bytes) => Some(bytes),
                Err((status, reason)) => {
                    push_failed_phase(
                        result,
                        "native_export",
                        export_time,
                        reason.clone(),
                        Some(exp_outcome.record),
                    );
                    return Err((status, reason));
                }
            }
        } else {
            None
        };
        staged_request = py_request;
        request_bytes =
            match read_bounded_regular(&staged_request, MAX_REQUEST_BYTES, "exported request.json")
            {
                Ok(b) => b,
                Err(err) => {
                    let (st, msg) = err.into_status();
                    result.phases.push(PhaseRecord {
                        phase: "native_export".to_owned(),
                        status: "failed".to_owned(),
                        elapsed_ms: export_time.as_millis() as u64,
                        detail: Some(msg.clone()),
                        child: Some(exp_outcome.record),
                    });
                    return Err((st, msg));
                }
            };
        let has_custom_routing_options =
            config.routing_options != crate::model::RoutingOptions::default();
        match serde_json::from_slice::<Input>(&request_bytes) {
            Ok(mut parsed_input) => {
                if parsed_input.source_id != admitted.source_sha256 {
                    let msg = "exported request source_id does not match staged source snapshot"
                        .to_owned();
                    result.phases.push(PhaseRecord {
                        phase: "native_export".to_owned(),
                        status: "failed".to_owned(),
                        elapsed_ms: export_time.as_millis() as u64,
                        detail: Some(msg.clone()),
                        child: Some(exp_outcome.record),
                    });
                    return Err((OperationStatus::ChildProcessError, msg));
                }
                if has_custom_routing_options {
                    parsed_input.routing_options = Some(config.routing_options.clone());
                    let updated_bytes = serde_json::to_vec(&parsed_input).map_err(|e| {
                        let msg = format!("failed to serialize request with routing_options: {e}");
                        result.phases.push(PhaseRecord {
                            phase: "native_export".to_owned(),
                            status: "failed".to_owned(),
                            elapsed_ms: export_time.as_millis() as u64,
                            detail: Some(msg.clone()),
                            child: Some(exp_outcome.record.clone()),
                        });
                        (OperationStatus::ChildProcessError, msg)
                    })?;
                    let opts_request = staging_dir.join("request-opts.json");
                    fs::write(&opts_request, &updated_bytes).map_err(|e| {
                        let msg = format!("failed to write staged request-opts.json: {e}");
                        result.phases.push(PhaseRecord {
                            phase: "native_export".to_owned(),
                            status: "failed".to_owned(),
                            elapsed_ms: export_time.as_millis() as u64,
                            detail: Some(msg.clone()),
                            child: Some(exp_outcome.record.clone()),
                        });
                        (OperationStatus::ChildProcessError, msg)
                    })?;
                    staged_request = opts_request;
                    request_bytes = updated_bytes;
                }
                refill_mode = RefillMode::for_input(&parsed_input);
            }
            Err(e) if has_custom_routing_options => {
                let msg = format!("failed to parse exported request.json for routing_options: {e}");
                result.phases.push(PhaseRecord {
                    phase: "native_export".to_owned(),
                    status: "failed".to_owned(),
                    elapsed_ms: export_time.as_millis() as u64,
                    detail: Some(msg.clone()),
                    child: Some(exp_outcome.record),
                });
                return Err((OperationStatus::ChildProcessError, msg));
            }
            Err(_) => {}
        }
        result.phases.push(PhaseRecord {
            phase: "native_export".to_owned(),
            status: "ok".to_owned(),
            elapsed_ms: export_time.as_millis() as u64,
            detail: result.export_fallback_reason.clone(),
            child: Some(exp_outcome.record),
        });
        published_table = py_pub_table;
        if let Some((elapsed, reference)) = reference {
            match reference {
                Ok(saved) => {
                    result.phases.push(PhaseRecord {
                        phase: "native_reference_drc".to_owned(),
                        status: "ok".to_owned(),
                        elapsed_ms: elapsed.as_millis() as u64,
                        detail: None,
                        child: saved.child.clone(),
                    });
                    saved_before_drc = Some(saved);
                }
                Err((st, msg, child)) => {
                    push_failed_phase(result, "native_reference_drc", elapsed, msg.clone(), child);
                    return Err((st, msg));
                }
            }
        }
    }

    let input_has_zones = refill_mode != RefillMode::NoZones;
    // Use the same effective pad geometry in every snapshot. Intermediate
    // refill trials depend on the Rust snapshot reader as well.
    let native_pads = if run_python_export && admitted.bridge_is_stock {
        export::native_pad_reader(&admitted.source_bytes)
    } else {
        None
    };
    let use_rust_apply = use_rust_bridge && native_pads.is_none();
    if native_pads.is_some() && input_has_zones {
        refill_mode = RefillMode::Validate;
    }
    let req_sha = sha256_hex(&request_bytes);
    result.request.request_sha256 = Some(req_sha.clone());
    result.request.request_bytes = Some(request_bytes.len() as u64);
    result.request.request_json = String::from_utf8(request_bytes.clone()).ok();

    thread::scope(|scope| {
        // The saved export reference is immutable. Computing its pour
        // contacts does not require a route or a candidate yet. If search
        // exits without a publishable plan, drop cancels the worker.
        let prepared = if use_rust_apply && input_has_zones && config.threads >= 2 {
            saved_before_drc.as_ref().and_then(|saved| {
                // Wait for the plan if the saved board may admit an exact
                // comparison of the fills without importing pcbnew.
                if saved.simple_pours.is_some() {
                    return None;
                }
                let mut worker = pour::Prepared::start(
                    scope,
                    config,
                    &admitted.bridge_path,
                    saved.board_path.clone(),
                    None,
                    staging_dir,
                    deadline,
                    stage_lease,
                )?;
                worker.ready();
                Some(worker)
            })
        } else {
            None
        };
        let mut evidence = ValidationEvidence {
            reference: saved_before_drc,
            checked: None,
            measured_route: false,
            apply_started: None,
        };
        // Phase 4: rust_route
        let check = early_drc::Pending::default();
        let reference_needed = evidence.reference.is_none();
        let bytes = &request_bytes;
        let start = |plan: &crate::model::Output| {
            let mut plan = plan.clone();
            plan.request_sha256 = Some(req_sha.clone());
            check.start(scope, move |cancel| {
                early_drc::prepare(
                    config,
                    admitted,
                    staging_dir,
                    bytes,
                    &plan,
                    reference_needed,
                    cancel,
                    deadline,
                    stage_lease,
                )
            });
        };
        let eligible = use_rust_apply
            && config.threads >= 2
            && refill_mode != RefillMode::Measure
            && admitted.dru_bytes.is_none()
            && admitted.footprint_table.is_none()
            && published_table.is_none();
        let plan = refill_mode.plan(config.threads, admitted.footprint_table.is_none());
        let measure =
            refill_mode == RefillMode::Measure || plan == crate::PortfolioPlan::ReserveIslands;
        let outcome = phase_rust_route_with_hook(
            &request_bytes,
            &req_sha,
            &admitted.source_sha256,
            NativeRouteStage {
                observer: eligible.then_some(&start as crate::BaselineObserver<'_>),
                dir: staging_dir,
                plan,
                measurement: measure.then_some((
                    admitted,
                    &config.python,
                    config.max_child_output_bytes,
                    stage_lease,
                    &mut evidence,
                )),
            },
            deadline,
            config.threads,
            result,
            None,
        );
        let won = outcome.is_ok()
            && result.winning_arm.as_deref() == Some(crate::SolveStrategy::baseline().name);
        // DRC may finish after the last arm. Charge that wait to validation
        // and keep the search phase independent of the worker's lifetime.
        let wait = Instant::now();
        match check.finish(won) {
            Ok(Some(checked)) => {
                evidence.checked = Some(checked);
                evidence.apply_started = Some(wait);
            }
            Ok(None) => {}
            Err((st, msg)) => {
                push_failed_phase(
                    result,
                    "native_apply_validate",
                    wait.elapsed(),
                    msg.clone(),
                    None,
                );
                return Err((st, msg));
            }
        }
        let (mut route_output, staged_plan, alternates) = outcome?;
        if use_rust_bridge {
            result.apply_fallback_reason = native_pads.map(str::to_owned);
        }
        execute_phase5_and_publish(
            scope,
            prepared,
            config,
            op_id,
            deadline,
            admitted,
            staging_dir,
            stage_lease,
            staged_source,
            &staged_request,
            &request_bytes,
            &req_sha,
            &footprint_options,
            published_table,
            input_has_zones,
            use_rust_apply,
            &mut evidence,
            &mut route_output,
            &alternates,
            staged_plan,
            result,
            hooks,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_phase5_and_publish<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    prepared: Option<pour::Prepared<'scope>>,
    config: &OperationConfig,
    op_id: &str,
    deadline: Instant,
    admitted: &AdmittedInputs,
    staging_dir: &Path,
    stage_lease: Option<&'scope std::process::ChildStdin>,
    staged_source: &Path,
    staged_request: &Path,
    request_bytes: &[u8],
    req_sha: &str,
    footprint_options: &[OsString],
    published_table: Option<Vec<u8>>,
    input_has_zones: bool,
    use_rust_apply: bool,
    evidence: &mut ValidationEvidence,
    route_output: &mut Output,
    alternates: &[(String, Output)],
    staged_plan: PathBuf,
    result: &mut OperationResult,
    hooks: &mut Option<CommitHooks<'_>>,
) -> Result<(), (OperationStatus, String)> {
    // Phase 5: native_apply_validate
    if let Err(err) = check_cancel_or_deadline(deadline) {
        push_failed_phase(
            result,
            "native_apply_validate",
            Duration::ZERO,
            err.1.clone(),
            None,
        );
        return Err(err);
    }
    let remaining_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if remaining_ms == 0 {
        let msg = "operation wall-clock timeout exceeded before apply".to_owned();
        push_failed_phase(
            result,
            "native_apply_validate",
            Duration::ZERO,
            msg.clone(),
            None,
        );
        return Err((OperationStatus::OperationTimeout, msg));
    }
    let candidate_bytes = if use_rust_apply {
        result.apply_backend = Some("rust".to_owned());
        let writer = apply::CopperWriter::new(&admitted.source_bytes, request_bytes);
        let saved = run_rust_apply_validate(
            scope,
            prepared,
            config,
            op_id,
            admitted,
            staging_dir,
            deadline,
            stage_lease,
            &writer,
            None,
            req_sha,
            published_table.as_deref(),
            route_output,
            alternates,
            &staged_plan,
            evidence,
            result,
        )?;
        shorten::after_validation(
            &writer,
            evidence.measured_route,
            saved,
            route_output,
            deadline,
            result,
            |trial, prior, stop, result| {
                let dir = staging_dir.join("shorten");
                run_rust_apply_validate(
                    scope,
                    None,
                    config,
                    op_id,
                    admitted,
                    &dir,
                    stop,
                    stage_lease,
                    &writer,
                    Some(prior),
                    req_sha,
                    published_table.as_deref(),
                    trial,
                    &[],
                    &dir.join("plan.json"),
                    evidence,
                    result,
                )
            },
        )?
    } else {
        result.apply_backend = Some("python".to_owned());
        let drc_timeout_secs = ((remaining_ms as f64) / 1000.0).max(0.05);
        let staged_candidate = staging_dir
            .join("output")
            .join(config.output.file_name().expect("admitted output filename"))
            .with_extension("kicad_pcb");
        let staged_report = staging_dir.join("apply-report.json");
        let mut apply_options: Vec<OsString> = vec![
            "--request".into(),
            staged_request.as_os_str().to_os_string(),
            "--original-source".into(),
            config.source.as_os_str().to_os_string(),
            "--drc-timeout".into(),
            format!("{drc_timeout_secs:.3}").into(),
            "--validation-report".into(),
            staged_report.as_os_str().to_os_string(),
        ];
        apply_options.extend_from_slice(&footprint_options);
        if let Some(pct) = config.pour_area_loss {
            apply_options.push("--pour-area-loss".into());
            apply_options.push(format!("{pct}").into());
        }
        if let Some(min_spokes) = config.pour_min_spokes {
            apply_options.push("--pour-min-spokes".into());
            apply_options.push(min_spokes.to_string().into());
        }
        let mut current_plan = staged_plan;
        let refill_file = staging_dir.join("refilled-copper.json");
        // Reuse the original routing options in the repair. The bridge requests
        // measured fill only for opens that the selected nets may reconnect.
        let mut request_refill = input_has_zones;
        let (apply_outcome, t_apply) = loop {
            let t_apply = Instant::now();
            let mut apply_args: Vec<OsString> = vec![
                "-B".into(),
                admitted.bridge_path.as_os_str().to_owned(),
                "apply".into(),
                staged_source.as_os_str().to_owned(),
                current_plan.as_os_str().to_owned(),
                staged_candidate.as_os_str().to_owned(),
            ];
            apply_args.extend_from_slice(&apply_options);
            if request_refill {
                apply_args.extend(["--refill-state".into(), refill_file.as_os_str().to_owned()]);
            }
            let outcome = run_bounded_child(
                &config.python,
                &apply_args,
                deadline,
                config.max_child_output_bytes,
                stage_lease,
            );
            if outcome.spawn_error.is_none()
                && !outcome.record.timed_out
                && !outcome.record.cancelled
                && !outcome.output_exceeded
                && outcome.record.signal.is_none()
                && outcome.record.exit_code == Some(0)
            {
                break (outcome, t_apply);
            }
            let (status, reason) = parse_child_failure(&outcome, "native_apply_validate");
            push_failed_phase(
                result,
                "native_apply_validate",
                t_apply.elapsed(),
                reason.clone(),
                Some(outcome.record),
            );
            // Only the first native apply is asked for readback. On its second
            // invocation the original source and native acceptance checks still apply.
            if !request_refill
                || status != OperationStatus::NativeValidationFailed
                || !refill_file.is_file()
            {
                return Err((status, reason));
            }
            check_cancel_or_deadline(deadline)?;
            let t_repair = Instant::now();
            let attempt = (|| {
                let bytes =
                    read_bounded_regular(&refill_file, MAX_REQUEST_BYTES, "native refill data")
                        .map_err(|e| e.into_status())?;
                let measured = serde_json::from_slice(&bytes).map_err(|e| {
                    (
                        OperationStatus::ChildProcessError,
                        format!("invalid native refill data: {e}"),
                    )
                })?;
                let input = serde_json::from_slice(&request_bytes).map_err(|e| {
                    (
                        OperationStatus::InternalError,
                        format!("cannot read original routing request: {e}"),
                    )
                })?;
                refill::repair_with_threads(
                    input,
                    measured,
                    route_output,
                    route_control(deadline),
                    config.threads,
                )?;
                check_cancel_or_deadline(deadline)?;
                let repair_plan = staging_dir.join("refill-plan.json");
                let plan_bytes = serde_json::to_vec(&route_output).map_err(|e| {
                    (
                        OperationStatus::InternalError,
                        format!("cannot encode repaired plan: {e}"),
                    )
                })?;
                write_file_create_new(&repair_plan, &plan_bytes, 0o600).map_err(|e| {
                    (
                        OperationStatus::InternalError,
                        format!("cannot stage repaired plan: {e}"),
                    )
                })?;
                Ok(repair_plan)
            })();
            result.routing = Some(summarize_routing(&route_output));
            match attempt {
                Ok(plan) => {
                    current_plan = plan;
                    request_refill = false;
                    result.phases.push(PhaseRecord {
                        phase: "rust_refill_repair".into(),
                        status: "ok".into(),
                        elapsed_ms: t_repair.elapsed().as_millis() as u64,
                        detail: None,
                        child: None,
                    });
                }
                Err((status, reason)) => {
                    push_failed_phase(
                        result,
                        "rust_refill_repair",
                        t_repair.elapsed(),
                        reason.clone(),
                        None,
                    );
                    return Err((status, reason));
                }
            }
        };
        if let Err(msg) = verify_regular_non_symlink(&staged_candidate, "candidate board") {
            let m = format!("native_apply_validate did not produce candidate board: {msg}");
            result.phases.push(PhaseRecord {
                phase: "native_apply_validate".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_apply.elapsed().as_millis() as u64,
                detail: Some(m.clone()),
                child: Some(apply_outcome.record),
            });
            return Err((OperationStatus::ChildProcessError, m));
        }
        let candidate_bytes =
            match read_bounded_regular(&staged_candidate, MAX_CANDIDATE_BYTES, "candidate board") {
                Ok(b) => b,
                Err(err) => {
                    let (st, msg) = err.into_status();
                    result.phases.push(PhaseRecord {
                        phase: "native_apply_validate".to_owned(),
                        status: "failed".to_owned(),
                        elapsed_ms: t_apply.elapsed().as_millis() as u64,
                        detail: Some(msg.clone()),
                        child: Some(apply_outcome.record),
                    });
                    return Err((st, msg));
                }
            };
        let candidate_sha256 = sha256_hex(&candidate_bytes);
        let candidate_bytes_len = candidate_bytes.len() as u64;

        if let Err(msg) = verify_regular_non_symlink(&staged_report, "apply-report.json") {
            let m = format!("native_apply_validate did not produce apply-report.json: {msg}");
            result.phases.push(PhaseRecord {
                phase: "native_apply_validate".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_apply.elapsed().as_millis() as u64,
                detail: Some(m.clone()),
                child: Some(apply_outcome.record),
            });
            return Err((OperationStatus::ChildProcessError, m));
        }
        let report_bytes =
            match read_bounded_regular(&staged_report, MAX_REQUEST_BYTES, "apply-report.json") {
                Ok(b) => b,
                Err(err) => {
                    let (st, msg) = err.into_status();
                    result.phases.push(PhaseRecord {
                        phase: "native_apply_validate".to_owned(),
                        status: "failed".to_owned(),
                        elapsed_ms: t_apply.elapsed().as_millis() as u64,
                        detail: Some(msg.clone()),
                        child: Some(apply_outcome.record),
                    });
                    return Err((st, msg));
                }
            };
        let report: ApplyValidationReport = match serde_json::from_slice(&report_bytes) {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("malformed apply-report.json: {e}");
                result.phases.push(PhaseRecord {
                    phase: "native_apply_validate".to_owned(),
                    status: "failed".to_owned(),
                    elapsed_ms: t_apply.elapsed().as_millis() as u64,
                    detail: Some(msg.clone()),
                    child: Some(apply_outcome.record),
                });
                return Err((OperationStatus::ChildProcessError, msg));
            }
        };
        let partial_net_filter = !config.routing_options.net_filters.is_empty();
        let unconnected_bad = if partial_net_filter {
            report
                .before_unconnected_count
                .is_none_or(|b| report.after_unconnected_count > b)
        } else {
            report.after_unconnected_count != 0
        };
        if report.schema != APPLY_REPORT_SCHEMA
            || report.version != APPLY_REPORT_VERSION
            || report.source_id != admitted.source_sha256
            || report.request_sha256 != req_sha
            || report.candidate_sha256 != candidate_sha256
            || report.candidate_bytes != candidate_bytes_len
            || unconnected_bad
            || report.introduced_violation_count != 0
            || report.added_track_count != route_output.added_tracks.len()
            || report.added_via_count != route_output.added_vias.len()
            || ((input_has_zones || report.has_copper_zones)
                && (!report.pour_integrity_checked || !report.pour_integrity_passed))
        {
            let msg = "apply-report.json failed consistency or native validation checks".to_owned();
            result.phases.push(PhaseRecord {
                phase: "native_apply_validate".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_apply.elapsed().as_millis() as u64,
                detail: Some(msg.clone()),
                child: Some(apply_outcome.record),
            });
            return Err((OperationStatus::NativeValidationFailed, msg));
        }
        result.phases.push(PhaseRecord {
            phase: "native_apply_validate".to_owned(),
            status: "ok".to_owned(),
            elapsed_ms: t_apply.elapsed().as_millis() as u64,
            detail: None,
            child: Some(apply_outcome.record),
        });
        candidate_bytes
    };
    let candidate_sha256 = sha256_hex(&candidate_bytes);
    let candidate_bytes_len = candidate_bytes.len() as u64;

    // Phase 6: final_publish
    if let Err(err) = check_cancel_or_deadline(deadline) {
        result.phases.push(PhaseRecord {
            phase: "final_publish".to_owned(),
            status: "failed".to_owned(),
            elapsed_ms: 0,
            detail: Some(err.1.clone()),
            child: None,
        });
        return Err(err);
    }
    let t_pub = Instant::now();
    // Both backends must preserve the original outlines, even when KiCad
    // has already normalized the board used for the initial DRC.
    if let Err(msg) = lettering::verify(&admitted.source_bytes, &candidate_bytes) {
        push_failed_phase(result, "final_publish", t_pub.elapsed(), msg.clone(), None);
        return Err((OperationStatus::NativeValidationFailed, msg));
    }
    let dest_name = match config.output.file_name() {
        Some(name) => name,
        None => {
            let msg = "output needs a filename".to_owned();
            push_failed_phase(result, "final_publish", t_pub.elapsed(), msg.clone(), None);
            return Err((OperationStatus::UsageRefused, msg));
        }
    };
    let mut pub_dir =
        OwnedTempDir::for_board(&config.output, op_id, deadline).inspect_err(|(_, reason)| {
            push_failed_phase(
                result,
                "final_publish",
                t_pub.elapsed(),
                reason.clone(),
                None,
            );
        })?;
    let pub_candidate = pub_dir
        .path()
        .expect("fresh publication dir")
        .join(dest_name);
    write_file_create_new(&pub_candidate, &candidate_bytes, 0o644).map_err(|e| {
        let msg = format!("cannot stage publication candidate: {e}");
        result.phases.push(PhaseRecord {
            phase: "final_publish".to_owned(),
            status: "failed".to_owned(),
            elapsed_ms: t_pub.elapsed().as_millis() as u64,
            detail: Some(msg.clone()),
            child: None,
        });
        (OperationStatus::PublicationRefused, msg)
    })?;

    if let Some(h) = hooks.as_mut() {
        if let Some(before) = h.before_commit.take() {
            before();
        }
    }
    let project = admitted.project_bytes.as_deref();
    let rules = admitted.dru_bytes.as_deref();
    let footprints = published_table.as_deref();
    let required = companions::Present {
        footprints: footprints.is_some(),
        project: project.is_some(),
        rules: rules.is_some(),
    };
    let destination_rules =
        || companions::inspect(&config.output, project, rules, footprints, required);
    let refused = |reason| (OperationStatus::PublicationRefused, reason);
    let prepare = || {
        check_cancel_or_deadline(deadline)?;
        check_output_preflight(&config.output, "output")?;
        let existing = companions::inspect(
            &config.output,
            project,
            rules,
            footprints,
            admitted.destination_companions,
        )
        .map_err(refused)?;
        companions::install(
            &pub_candidate,
            &config.output,
            project,
            rules,
            footprints,
            existing,
        )
        .map_err(|e| refused(e.to_string()))?;
        destination_rules().map_err(refused)?;
        check_cancel_or_deadline(deadline)
    };
    if let Err((status, reason)) = prepare() {
        push_failed_phase(
            result,
            "final_publish",
            t_pub.elapsed(),
            reason.clone(),
            None,
        );
        return Err((status, reason));
    }
    match fs::hard_link(&pub_candidate, &config.output) {
        Ok(()) => {
            result.publication.commit_point_reached = true;
            result.publication.published = true;
            result.publication.output_sha256 = Some(candidate_sha256);
            result.publication.output_bytes = Some(candidate_bytes_len);
            if let Err(e) = sync_published_directory(&config.output) {
                result.publication.ambiguous_termination = true;
                let note = e.to_string();
                result.publication.reconciliation_note = Some(note.clone());
                push_failed_phase(result, "final_publish", t_pub.elapsed(), note.clone(), None);
                return Err((OperationStatus::AmbiguousTermination, note));
            }
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            result.publication.published = false;
            let note = "destination appeared concurrently before hard_link; incumbent preserved"
                .to_owned();
            result.publication.reconciliation_note = Some(note.clone());
            result.phases.push(PhaseRecord {
                phase: "final_publish".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_pub.elapsed().as_millis() as u64,
                detail: Some(note.clone()),
                child: None,
            });
            return Err((OperationStatus::DestinationExists, note));
        }
        Err(e) => {
            result.publication.published = false;
            let msg = format!(
                "cannot link published board {}: {e}",
                config.output.display()
            );
            result.phases.push(PhaseRecord {
                phase: "final_publish".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_pub.elapsed().as_millis() as u64,
                detail: Some(msg.clone()),
                child: None,
            });
            return Err((OperationStatus::PublicationRefused, msg));
        }
    }

    if let Some(h) = hooks.as_mut() {
        if let Some(after) = h.after_commit.take() {
            after();
        }
    }
    if let Some(sig) = cancellation_signal() {
        result.publication.ambiguous_termination = true;
        let note = format!(
            "signal {sig} received after destination publication; destination preserved and not unlinked"
        );
        result.publication.reconciliation_note = Some(note.clone());
        result.phases.push(PhaseRecord {
            phase: "final_publish".to_owned(),
            status: "failed".to_owned(),
            elapsed_ms: t_pub.elapsed().as_millis() as u64,
            detail: Some(note.clone()),
            child: None,
        });
        return Err((OperationStatus::AmbiguousTermination, note));
    }

    let finish = destination_rules()
        .map_err(|e| format!("destination rule context changed: {e}"))
        .and_then(|_| pub_dir.cleanup());
    if let Err(reason) = finish {
        let note = format!("board was published: {reason}");
        result.publication.ambiguous_termination = true;
        result.publication.reconciliation_note = Some(note.clone());
        push_failed_phase(result, "final_publish", t_pub.elapsed(), note.clone(), None);
        return Err((OperationStatus::AmbiguousTermination, note));
    }

    drop(pub_dir);
    if let Some(save_req) = &config.save_request {
        if let Err(e) = atomic_hard_link_publish(save_req, &request_bytes, op_id, 0o644, || {
            result.request.saved_request_path = Some(save_req.display().to_string());
        }) {
            result.publication.ambiguous_termination = true;
            let note = format!(
                "destination board was published, but saving --save-request {} failed: {e}",
                save_req.display()
            );
            result.publication.reconciliation_note = Some(note.clone());
            result.phases.push(PhaseRecord {
                phase: "final_publish".to_owned(),
                status: "failed".to_owned(),
                elapsed_ms: t_pub.elapsed().as_millis() as u64,
                detail: Some(note.clone()),
                child: None,
            });
            return Err((OperationStatus::AmbiguousTermination, note));
        }
    }

    result.phases.push(PhaseRecord {
        phase: "final_publish".to_owned(),
        status: "ok".to_owned(),
        elapsed_ms: t_pub.elapsed().as_millis() as u64,
        detail: None,
        child: None,
    });
    Ok(())
}

const USAGE_MSG: &str = "usage: kicad-route-engine route-native <SOURCE.kicad_pcb> <OUTPUT.kicad_pcb> [--rules <RULES.json>] [--project <PROJECT.kicad_pro>] [--limits <LIMITS.json>] [--max-expansions <N>] [--threads <N|auto>] [--bridge-mode <auto|rust|python>] [--grid-step <MM>] [--layer-policy-json <JSON>] [--operation-result <OP_RESULT.json>] [--save-request <REQUEST.json>] [--native-bridge <RUST_ENGINE_KICAD.py>] [--python <PYTHON_BIN>] [--timeout-ms <MS>] [--max-child-output-bytes <BYTES>] [--pour-area-loss <PCT>] [--pour-min-spokes <N>] [--diff-pairs <auto|P,N>] [--pair-layers <LAYER...>] [--no-short-pair-deferral] [--diff-pair-intra-match] [--length-match-tolerance <MM>] [--meander-amplitude <MM>] [--length-match-group <SPEC...>] [--length-match-group-json <JSON>] [--group-match-tolerance <MM>] [--group-delay-tolerance <PS>] [--group-meander-amplitude <MM>] [--group-meander-spacing <WIDTHS>] [--pair-impedance <OHM>] [--impedance-tolerance <PCT>] [--impedance-reference <NET>] [--impedance-uncoupled <MM>] [--ac-couple-chain-json <JSON>] [--ac-match-tolerance <MM>] [--ac-meander-amplitude <MM>] [--bus] [--bus-detection-radius <MM>] [--bus-attraction-radius <MM>] [--bus-attraction-bonus <N>] [--bus-min-nets <N>] [--protect <none|existing|human|locked>] [--nets <NET...>]";

fn auto_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
}

fn parse_threads_spec(raw: &str, label: &str) -> Result<usize, String> {
    if raw == "auto" {
        return Ok(auto_threads());
    }
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{label} must be 'auto' or a positive integer >= 1"));
    }
    let parsed: usize = raw
        .parse()
        .map_err(|_| format!("{label} integer value out of range"))?;
    if parsed == 0 {
        return Err(format!("{label} must be at least 1"));
    }
    Ok(parsed)
}

fn parse_bridge_mode(raw: &str) -> Result<BridgeMode, String> {
    match raw {
        "auto" => Ok(BridgeMode::Auto),
        "rust" => Ok(BridgeMode::Rust),
        "python" => Ok(BridgeMode::Python),
        _ => Err("--bridge-mode must be one of: auto, rust, python".to_owned()),
    }
}

fn take_flag_value(
    args: &[OsString],
    idx: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<OsString, String> {
    if let Some(val) = inline {
        if val.is_empty() {
            return Err(format!("{flag} requires a non-empty value"));
        }
        return Ok(OsString::from(val));
    }
    *idx += 1;
    let val = args
        .get(*idx)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    if val.is_empty() {
        return Err(format!("{flag} requires a non-empty value"));
    }
    Ok(val.clone())
}

fn parse_u64_flag(val: &OsString, flag: &str, min: u64, max: u64) -> Result<u64, String> {
    let s = val
        .to_str()
        .ok_or_else(|| format!("{flag} must be valid UTF-8 integer"))?;
    let parsed: u64 = s
        .parse()
        .map_err(|_| format!("{flag} must be an integer in {min}..={max}"))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!("{flag} must be in {min}..={max}"));
    }
    Ok(parsed)
}

fn parse_f64_flag(val: &OsString, flag: &str, strictly_positive: bool) -> Result<f64, String> {
    let s = val
        .to_str()
        .ok_or_else(|| format!("{flag} must be a valid UTF-8 number"))?;
    let parsed: f64 = s
        .parse()
        .map_err(|_| format!("{flag} must be a finite number"))?;
    let valid = if strictly_positive {
        parsed.is_finite() && parsed > 0.0
    } else {
        parsed.is_finite() && parsed >= 0.0
    };
    if !valid {
        let cmp = if strictly_positive { "> 0" } else { ">= 0" };
        return Err(format!("{flag} must be finite and {cmp}"));
    }
    Ok(parsed)
}

fn f64_scaled_to_i64(val: f64, scale: f64, flag: &str) -> Result<i64, String> {
    let scaled = (val * scale).round();
    if !scaled.is_finite() || scaled >= -(i64::MIN as f64) || scaled < (i64::MIN as f64) {
        return Err(format!("{flag} value out of representable range"));
    }
    Ok(scaled as i64)
}

fn take_flag_str(
    args: &[OsString],
    idx: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, String> {
    let raw = take_flag_value(args, idx, inline, flag)?;
    raw.into_string()
        .map_err(|_| format!("{flag} value must be valid UTF-8"))
}

fn take_variadic_strs(
    args: &[OsString],
    idx: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<Vec<String>, String> {
    if let Some(val) = inline {
        if val.is_empty() {
            return Err(format!("{flag} requires at least one non-empty value"));
        }
        let items: Vec<String> = val
            .split(',')
            .filter(|part| !part.is_empty())
            .map(|part| part.to_owned())
            .collect();
        if items.is_empty() {
            return Err(format!("{flag} requires at least one non-empty value"));
        }
        return Ok(items);
    }
    let mut items = Vec::new();
    while let Some(next) = args.get(*idx + 1) {
        let Some(s) = next.to_str() else {
            return Err(format!("{flag} values must be valid UTF-8"));
        };
        if s == "--" || s.starts_with('-') {
            break;
        }
        if s.is_empty() {
            return Err(format!("{flag} requires non-empty values"));
        }
        items.push(s.to_owned());
        *idx += 1;
    }
    if items.is_empty() {
        return Err(format!("{flag} requires at least one value"));
    }
    Ok(items)
}

pub fn parse_cli_args(args: &[OsString]) -> Result<OperationConfig, String> {
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut rules: Option<PathBuf> = None;
    let mut project: Option<PathBuf> = None;
    let mut limits: Option<PathBuf> = None;
    let mut max_expansions: Option<u64> = None;
    let mut operation_result: Option<PathBuf> = None;
    let mut save_request: Option<PathBuf> = None;
    let mut native_bridge: Option<PathBuf> = None;
    let mut python: Option<PathBuf> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut max_child_output_bytes: Option<usize> = None;
    let mut pour_area_loss: Option<f64> = None;
    let mut pour_min_spokes: Option<u32> = None;
    let mut threads: Option<usize> = None;
    let mut bridge_mode: Option<BridgeMode> = None;
    let mut routing_options = crate::model::RoutingOptions::default();
    let mut bus = crate::model::BusOptions::default();
    let mut bus_flags = HashSet::new();
    let mut saw_pair_layers = false;
    let mut saw_length_match_tolerance = false;
    let mut saw_meander_amplitude = false;
    let mut saw_group_match_tolerance = false;
    let mut saw_group_delay_tolerance = false;
    let mut saw_group_meander_amplitude = false;
    let mut saw_group_meander_spacing = false;
    let mut saw_pair_impedance = false;
    let mut saw_impedance_tolerance = false;
    let mut saw_impedance_reference = false;
    let mut saw_impedance_uncoupled = false;
    let mut saw_ac_match_tolerance = false;
    let mut saw_ac_meander_amplitude = false;
    let mut saw_protect = false;
    let mut last_variadic_target: Option<&'static str> = None;
    let mut after_double_dash = false;
    let flush_variadic_positionals =
        |last_variadic_target: &mut Option<&'static str>,
         positional: &mut Vec<PathBuf>,
         routing_options: &mut crate::model::RoutingOptions| {
            let Some(target) = last_variadic_target.take() else {
                return;
            };
            if positional.len() >= 2 {
                return;
            }
            let target_vec: Option<&mut Vec<String>> = match target {
                "pair_layers" => Some(&mut routing_options.pair_layers),
                "nets" => Some(&mut routing_options.net_filters),
                "group" => routing_options
                    .length_match_groups
                    .last_mut()
                    .map(|g| &mut g.members),
                _ => None,
            };
            if let Some(items) = target_vec {
                let needed = 2 - positional.len();
                let max_take = needed.min(items.len().saturating_sub(1));
                let mut k = 0usize;
                while k < max_take
                    && items[items.len() - 1 - k]
                        .to_ascii_lowercase()
                        .ends_with(".kicad_pcb")
                {
                    k += 1;
                }
                if k > 0 {
                    let start = items.len() - k;
                    let stolen: Vec<String> = items.drain(start..).collect();
                    for s in stolen {
                        positional.push(PathBuf::from(s));
                    }
                }
            }
        };

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if !after_double_dash && arg == "--" {
            flush_variadic_positionals(
                &mut last_variadic_target,
                &mut positional,
                &mut routing_options,
            );
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash {
            if let Some(s) = arg.to_str() {
                if s.starts_with('-') {
                    flush_variadic_positionals(
                        &mut last_variadic_target,
                        &mut positional,
                        &mut routing_options,
                    );
                    let (flag, inline) = match s.split_once('=') {
                        Some((f, v)) => (f, Some(v)),
                        None => (s, None),
                    };
                    match flag {
                        "--rules" => {
                            if rules.is_some() {
                                return Err("duplicate --rules flag".to_owned());
                            }
                            rules =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--project" => {
                            if project.is_some() {
                                return Err("duplicate --project flag".to_owned());
                            }
                            project =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--limits" => {
                            if limits.is_some() {
                                return Err("duplicate --limits flag".to_owned());
                            }
                            limits =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--max-expansions" => {
                            if max_expansions.is_some() {
                                return Err("duplicate --max-expansions flag".to_owned());
                            }
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            max_expansions =
                                Some(parse_u64_flag(&val, flag, 1, crate::model::MAX_EXPANSIONS)?);
                        }
                        "--operation-result" => {
                            if operation_result.is_some() {
                                return Err("duplicate --operation-result flag".to_owned());
                            }
                            operation_result =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--save-request" => {
                            if save_request.is_some() {
                                return Err("duplicate --save-request flag".to_owned());
                            }
                            save_request =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--native-bridge" => {
                            if native_bridge.is_some() {
                                return Err("duplicate --native-bridge flag".to_owned());
                            }
                            native_bridge =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--python" => {
                            if python.is_some() {
                                return Err("duplicate --python flag".to_owned());
                            }
                            python =
                                Some(PathBuf::from(take_flag_value(args, &mut i, inline, flag)?));
                        }
                        "--timeout-ms" => {
                            if timeout_ms.is_some() {
                                return Err("duplicate --timeout-ms flag".to_owned());
                            }
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            timeout_ms =
                                Some(parse_u64_flag(&val, flag, MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)?);
                        }
                        "--max-child-output-bytes" => {
                            if max_child_output_bytes.is_some() {
                                return Err("duplicate --max-child-output-bytes flag".to_owned());
                            }
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let parsed = parse_u64_flag(
                                &val,
                                flag,
                                MIN_CHILD_OUTPUT_BYTES as u64,
                                MAX_CHILD_OUTPUT_BYTES as u64,
                            )?;
                            max_child_output_bytes = Some(parsed as usize);
                        }
                        "--pour-area-loss" => {
                            if pour_area_loss.is_some() {
                                return Err("duplicate --pour-area-loss flag".to_owned());
                            }
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let s = val.to_str().ok_or_else(|| {
                                "--pour-area-loss must be a valid UTF-8 number".to_owned()
                            })?;
                            let parsed: f64 = s.parse().map_err(|_| {
                                "--pour-area-loss must be a finite percentage in 0..=100".to_owned()
                            })?;
                            if !parsed.is_finite() || !(0.0..=100.0).contains(&parsed) {
                                return Err(
                                    "--pour-area-loss must be a finite percentage in 0..=100"
                                        .to_owned(),
                                );
                            }
                            pour_area_loss = Some(parsed);
                        }
                        "--pour-min-spokes" => {
                            if pour_min_spokes.is_some() {
                                return Err("duplicate --pour-min-spokes flag".to_owned());
                            }
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let parsed = parse_u64_flag(&val, flag, 0, 16)?;
                            pour_min_spokes = Some(parsed as u32);
                            last_variadic_target = None;
                        }
                        "--diff-pairs" => {
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            if val == "auto" {
                                if routing_options.diff_pairs_mode.is_some() {
                                    return Err("duplicate --diff-pairs auto flag".to_owned());
                                }
                                if !routing_options.explicit_pairs.is_empty() {
                                    return Err(
                                        "cannot combine --diff-pairs auto with explicit --diff-pairs P,N"
                                            .to_owned(),
                                    );
                                }
                                routing_options.diff_pairs_mode =
                                    Some(crate::model::DiffPairsMode::Auto);
                            } else {
                                if routing_options.diff_pairs_mode.is_some() {
                                    return Err(
                                        "cannot combine --diff-pairs auto with explicit --diff-pairs P,N"
                                            .to_owned(),
                                    );
                                }
                                let parts: Vec<&str> = val.split(',').collect();
                                if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
                                    return Err(
                                        "--diff-pairs requires 'auto' or '<POS_NET>,<NEG_NET>'"
                                            .to_owned(),
                                    );
                                }
                                routing_options
                                    .explicit_pairs
                                    .push([parts[0].to_owned(), parts[1].to_owned()]);
                            }
                            last_variadic_target = None;
                        }
                        "--pair-layers" => {
                            if saw_pair_layers {
                                return Err("duplicate --pair-layers flag".to_owned());
                            }
                            saw_pair_layers = true;
                            routing_options.pair_layers =
                                take_variadic_strs(args, &mut i, inline, flag)?;
                            last_variadic_target = if inline.is_none() {
                                Some("pair_layers")
                            } else {
                                None
                            };
                        }
                        "--no-short-pair-deferral" => {
                            if inline.is_some() {
                                return Err("--no-short-pair-deferral takes no value".to_owned());
                            }
                            routing_options.no_short_pair_deferral = true;
                            last_variadic_target = None;
                        }
                        "--diff-pair-intra-match" => {
                            if inline.is_some() {
                                return Err("--diff-pair-intra-match takes no value".to_owned());
                            }
                            routing_options.intra_match = true;
                            last_variadic_target = None;
                        }
                        "--length-match-tolerance" => {
                            if saw_length_match_tolerance {
                                return Err("duplicate --length-match-tolerance flag".to_owned());
                            }
                            saw_length_match_tolerance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, false)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if mm > 0.0 && nm == 0 {
                                return Err(format!("{flag} non-zero values must be >= 1 nm"));
                            }
                            routing_options.length_match_tolerance_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--meander-amplitude" => {
                            if saw_meander_amplitude {
                                return Err("duplicate --meander-amplitude flag".to_owned());
                            }
                            saw_meander_amplitude = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, true)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if nm <= 0 {
                                return Err(format!("{flag} must be >= 1 nm"));
                            }
                            routing_options.meander_amplitude_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--length-match-group" => {
                            let members = take_variadic_strs(args, &mut i, inline, flag)?;
                            routing_options.length_match_groups.push(
                                crate::model::LengthMatchGroupSpec {
                                    members,
                                    ..Default::default()
                                },
                            );
                            last_variadic_target = if inline.is_none() {
                                Some("group")
                            } else {
                                None
                            };
                        }
                        "--length-match-group-json" => {
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            let trimmed = val.trim();
                            if trimmed.starts_with('[') {
                                let members: Vec<String> =
                                    serde_json::from_str(trimmed).map_err(|e| {
                                        format!("invalid --length-match-group-json array: {e}")
                                    })?;
                                if members.len() < 2 || members.iter().any(|m| m.is_empty()) {
                                    return Err(
                                        "--length-match-group-json array requires at least two non-empty members"
                                            .to_owned(),
                                    );
                                }
                                routing_options.length_match_groups.push(
                                    crate::model::LengthMatchGroupSpec {
                                        members,
                                        ..Default::default()
                                    },
                                );
                            } else if trimmed.starts_with('{') {
                                let spec: crate::model::LengthMatchGroupSpec =
                                    serde_json::from_str(trimmed).map_err(|e| {
                                        format!("invalid --length-match-group-json object: {e}")
                                    })?;
                                if spec.members.is_empty() && spec.from_to.is_empty() {
                                    return Err("--length-match-group-json spec must not be empty"
                                        .to_owned());
                                }
                                if spec.members.iter().any(|m| m.is_empty()) {
                                    return Err(
                                        "--length-match-group-json members must be non-empty strings"
                                            .to_owned(),
                                    );
                                }
                                if !spec.members.is_empty() && spec.members.len() < 2 {
                                    return Err(
                                        "--length-match-group-json members requires at least two entries"
                                            .to_owned(),
                                    );
                                }
                                if spec
                                    .from_to
                                    .iter()
                                    .any(|pair| pair[0].is_empty() || pair[1].is_empty())
                                {
                                    return Err(
                                        "--length-match-group-json from_to entries must be non-empty strings"
                                            .to_owned(),
                                    );
                                }
                                if spec.members.is_empty() && spec.from_to.len() < 2 {
                                    return Err(
                                        "--length-match-group-json from_to requires at least two entries when members is omitted"
                                            .to_owned(),
                                    );
                                }
                                if spec.tolerance_nm.is_some_and(|v| v < 0) {
                                    return Err(
                                        "--length-match-group-json tolerance_nm must be >= 0"
                                            .to_owned(),
                                    );
                                }
                                if spec.delay_tolerance_as.is_some_and(|v| v < 0) {
                                    return Err(
                                        "--length-match-group-json delay_tolerance_as must be >= 0"
                                            .to_owned(),
                                    );
                                }
                                if spec.tolerance_nm.is_some() && spec.delay_tolerance_as.is_some()
                                {
                                    return Err(
                                        "--length-match-group-json tolerance_nm and delay_tolerance_as are mutually exclusive"
                                            .to_owned(),
                                    );
                                }
                                if spec.meander_amplitude_nm.is_some_and(|v| v <= 0) {
                                    return Err(
                                        "--length-match-group-json meander_amplitude_nm must be > 0"
                                            .to_owned(),
                                    );
                                }
                                if spec
                                    .meander_spacing_widths
                                    .is_some_and(|v| !v.is_finite() || v < 1.0)
                                {
                                    return Err(
                                        "--length-match-group-json meander_spacing_widths must be finite and >= 1.0"
                                            .to_owned(),
                                    );
                                }
                                routing_options.length_match_groups.push(spec);
                            } else {
                                return Err(
                                    "--length-match-group-json must be a JSON array or object"
                                        .to_owned(),
                                );
                            }
                            last_variadic_target = None;
                        }
                        "--group-match-tolerance" => {
                            if saw_group_match_tolerance {
                                return Err("duplicate --group-match-tolerance flag".to_owned());
                            }
                            saw_group_match_tolerance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, false)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if mm > 0.0 && nm == 0 {
                                return Err(format!("{flag} non-zero values must be >= 1 nm"));
                            }
                            routing_options.group_match_tolerance_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--group-delay-tolerance" => {
                            if saw_group_delay_tolerance {
                                return Err("duplicate --group-delay-tolerance flag".to_owned());
                            }
                            saw_group_delay_tolerance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let ps = parse_f64_flag(&val, flag, false)?;
                            let as_val = f64_scaled_to_i64(ps, 1_000_000.0, flag)?;
                            if ps > 0.0 && as_val == 0 {
                                return Err(format!("{flag} non-zero values must be >= 1 as"));
                            }
                            routing_options.group_delay_tolerance_as = Some(as_val);
                            last_variadic_target = None;
                        }
                        "--group-meander-amplitude" => {
                            if saw_group_meander_amplitude {
                                return Err("duplicate --group-meander-amplitude flag".to_owned());
                            }
                            saw_group_meander_amplitude = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, true)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if nm <= 0 {
                                return Err(format!("{flag} must be >= 1 nm"));
                            }
                            routing_options.group_meander_amplitude_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--group-meander-spacing" => {
                            if saw_group_meander_spacing {
                                return Err("duplicate --group-meander-spacing flag".to_owned());
                            }
                            saw_group_meander_spacing = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let widths = parse_f64_flag(&val, flag, true)?;
                            if widths < 1.0 {
                                return Err("--group-meander-spacing must be >= 1.0".to_owned());
                            }
                            routing_options.group_meander_spacing_widths = Some(widths);
                            last_variadic_target = None;
                        }
                        "--pair-impedance" => {
                            if saw_pair_impedance {
                                return Err("duplicate --pair-impedance flag".to_owned());
                            }
                            saw_pair_impedance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            routing_options.pair_impedance_ohm =
                                Some(parse_f64_flag(&val, flag, true)?);
                            last_variadic_target = None;
                        }
                        "--impedance-tolerance" => {
                            if saw_impedance_tolerance {
                                return Err("duplicate --impedance-tolerance flag".to_owned());
                            }
                            saw_impedance_tolerance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            routing_options.impedance_tolerance_pct =
                                Some(parse_f64_flag(&val, flag, true)?);
                            last_variadic_target = None;
                        }
                        "--impedance-reference" => {
                            if saw_impedance_reference {
                                return Err("duplicate --impedance-reference flag".to_owned());
                            }
                            saw_impedance_reference = true;
                            routing_options.impedance_reference =
                                Some(take_flag_str(args, &mut i, inline, flag)?);
                            last_variadic_target = None;
                        }
                        "--impedance-uncoupled" => {
                            if saw_impedance_uncoupled {
                                return Err("duplicate --impedance-uncoupled flag".to_owned());
                            }
                            saw_impedance_uncoupled = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, false)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if mm > 0.0 && nm == 0 {
                                return Err(format!("{flag} non-zero values must be >= 1 nm"));
                            }
                            routing_options.impedance_uncoupled_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--ac-couple-chain-json" => {
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            let refs: Vec<String> =
                                serde_json::from_str(val.trim()).map_err(|e| {
                                    format!("invalid --ac-couple-chain-json array: {e}")
                                })?;
                            if refs.len() < 2 || refs.iter().any(|r| r.is_empty()) {
                                return Err(
                                    "--ac-couple-chain-json requires at least two non-empty bridge references"
                                        .to_owned(),
                                );
                            }
                            routing_options.ac_couple_chains.push(refs);
                            last_variadic_target = None;
                        }
                        "--ac-match-tolerance" => {
                            if saw_ac_match_tolerance {
                                return Err("duplicate --ac-match-tolerance flag".to_owned());
                            }
                            saw_ac_match_tolerance = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, true)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if nm <= 0 {
                                return Err(format!("{flag} must be >= 1 nm"));
                            }
                            routing_options.ac_match_tolerance_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--ac-meander-amplitude" => {
                            if saw_ac_meander_amplitude {
                                return Err("duplicate --ac-meander-amplitude flag".to_owned());
                            }
                            saw_ac_meander_amplitude = true;
                            let val = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&val, flag, true)?;
                            let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                            if nm <= 0 {
                                return Err(format!("{flag} must be >= 1 nm"));
                            }
                            routing_options.ac_meander_amplitude_nm = Some(nm);
                            last_variadic_target = None;
                        }
                        "--layer-policy-json" => {
                            if routing_options.layer_policy.is_some() {
                                return Err("duplicate --layer-policy-json".into());
                            }
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            let policy: crate::model::LayerPolicy = serde_json::from_str(&val)
                                .map_err(|e| format!("invalid --layer-policy-json: {e}"))?;
                            policy.validate().map_err(|e| e.reason)?;
                            routing_options.layer_policy = Some(policy);
                        }
                        "--grid-step" => {
                            if routing_options.grid_step_nm.is_some() {
                                return Err("duplicate --grid-step flag".into());
                            }
                            let value = take_flag_value(args, &mut i, inline, flag)?;
                            let mm = parse_f64_flag(&value, flag, true)?;
                            if !(0.000001..=crate::model::MAX_NM as f64 / 1_000_000.0).contains(&mm)
                            {
                                return Err(
                                    "--grid-step must be in the supported range 0.000001..=100 mm"
                                        .into(),
                                );
                            }
                            routing_options.grid_step_nm =
                                Some(f64_scaled_to_i64(mm, 1_000_000.0, flag)?);
                        }
                        "--bus"
                        | "--bus-detection-radius"
                        | "--bus-attraction-radius"
                        | "--bus-attraction-bonus"
                        | "--bus-min-nets" => {
                            if !bus_flags.insert(flag) {
                                return Err(format!("duplicate {flag} flag"));
                            }
                            if flag == "--bus" {
                                if inline.is_some() {
                                    return Err("--bus takes no value".to_owned());
                                }
                            } else {
                                let value = take_flag_value(args, &mut i, inline, flag)?;
                                match flag {
                                    "--bus-attraction-bonus" => {
                                        bus.attraction_bonus =
                                            parse_u64_flag(&value, flag, 0, u32::MAX.into())?
                                                as u32;
                                    }
                                    "--bus-min-nets" => {
                                        bus.min_nets =
                                            parse_u64_flag(&value, flag, 2, usize::MAX as u64)?
                                                as usize;
                                    }
                                    _ => {
                                        let mm = parse_f64_flag(&value, flag, true)?;
                                        if mm < 0.000001 {
                                            return Err(format!("{flag} must be at least 1 nm"));
                                        }
                                        let nm = f64_scaled_to_i64(mm, 1_000_000.0, flag)?;
                                        if flag == "--bus-detection-radius" {
                                            bus.detection_radius_nm = nm;
                                        } else {
                                            bus.attraction_radius_nm = nm;
                                        }
                                    }
                                }
                            }
                        }
                        "--protect" => {
                            if saw_protect {
                                return Err("duplicate --protect flag".to_owned());
                            }
                            saw_protect = true;
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            let mode = match val.as_str() {
                                "none" => crate::model::ProtectMode::None,
                                "existing" => crate::model::ProtectMode::Existing,
                                "human" => crate::model::ProtectMode::Human,
                                "locked" => crate::model::ProtectMode::Locked,
                                _ => {
                                    return Err(
                                        "--protect must be one of: none, existing, human, locked"
                                            .to_owned(),
                                    );
                                }
                            };
                            routing_options.protect_mode = Some(mode);
                            last_variadic_target = None;
                        }
                        "--threads" => {
                            if threads.is_some() {
                                return Err("duplicate --threads flag".to_owned());
                            }
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            threads = Some(parse_threads_spec(&val, "--threads")?);
                            last_variadic_target = None;
                        }
                        "--bridge-mode" => {
                            if bridge_mode.is_some() {
                                return Err("duplicate --bridge-mode flag".to_owned());
                            }
                            let val = take_flag_str(args, &mut i, inline, flag)?;
                            bridge_mode = Some(parse_bridge_mode(&val)?);
                            last_variadic_target = None;
                        }
                        "--nets" => {
                            let items = take_variadic_strs(args, &mut i, inline, flag)?;
                            routing_options.net_filters.extend(items);
                            last_variadic_target =
                                if inline.is_none() { Some("nets") } else { None };
                        }
                        _ => return Err(format!("unknown flag: {flag}")),
                    }
                    i += 1;
                    continue;
                }
            }
        }
        if arg.is_empty() {
            return Err("positional path must be non-empty".to_owned());
        }
        positional.push(PathBuf::from(arg));
        i += 1;
    }

    flush_variadic_positionals(
        &mut last_variadic_target,
        &mut positional,
        &mut routing_options,
    );

    if bus_flags.contains("--bus") {
        routing_options.bus = Some(bus);
    } else if !bus_flags.is_empty() {
        return Err("bus controls require --bus".into());
    }
    if positional.len() != 2 {
        return Err(format!(
            "expected <SOURCE.kicad_pcb> <OUTPUT.kicad_pcb>, got {} positional arguments",
            positional.len()
        ));
    }
    let mut pos_iter = positional.into_iter();
    let source = pos_iter.next().unwrap();
    let output = pos_iter.next().unwrap();
    let resolved_threads = match threads {
        Some(n) => n,
        None => match std::env::var("AGENT_EE_ROUTER_THREADS") {
            Ok(val) => parse_threads_spec(val.trim(), "AGENT_EE_ROUTER_THREADS")?,
            Err(std::env::VarError::NotPresent) => auto_threads(),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err("AGENT_EE_ROUTER_THREADS must be valid UTF-8".to_owned());
            }
        },
    };
    Ok(OperationConfig {
        source,
        output,
        rules,
        project,
        limits,
        max_expansions: max_expansions.unwrap_or(DEFAULT_MAX_EXPANSIONS),
        operation_result,
        save_request,
        native_bridge,
        python: python.unwrap_or_else(|| PathBuf::from("/usr/bin/python3")),
        timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
        max_child_output_bytes: max_child_output_bytes.unwrap_or(DEFAULT_MAX_CHILD_OUTPUT_BYTES),
        pour_area_loss,
        pour_min_spokes,
        threads: resolved_threads,
        bridge_mode: bridge_mode.unwrap_or(BridgeMode::Auto),
        routing_options,
    })
}

fn usage_error_result(reason: String) -> OperationResult {
    let op_id = generate_operation_id();
    OperationResult {
        schema: OPERATION_SCHEMA.to_owned(),
        version: OPERATION_VERSION,
        operation_id: op_id,
        binary: compute_binary_identity(),
        status: OperationStatus::UsageRefused,
        exit_code: OperationStatus::UsageRefused.exit_code(),
        reason: Some(reason),
        source: SourceRecord {
            original_path: String::new(),
            canonical_path: None,
            source_sha256: None,
            source_bytes: None,
            sidecar_check: SidecarCheck::default(),
            snapshot_sha256: None,
        },
        request: RequestRecord {
            rules_path: None,
            rules_sha256: None,
            project_path: None,
            project_sha256: None,
            dru_path: None,
            dru_sha256: None,
            limits_path: None,
            limits_sha256: None,
            max_expansions: DEFAULT_MAX_EXPANSIONS,
            request_sha256: None,
            request_bytes: None,
            saved_request_path: None,
            request_json: None,
        },
        budgets: BudgetsRecord {
            work_limits: None,
            max_expansions: DEFAULT_MAX_EXPANSIONS,
            operation_timeout_ms: DEFAULT_TIMEOUT_MS,
            child_output_limit_bytes: DEFAULT_MAX_CHILD_OUTPUT_BYTES,
            wall_elapsed_ms: 0,
        },
        phases: Vec::new(),
        export_backend: None,
        apply_backend: None,
        export_fallback_reason: None,
        apply_fallback_reason: None,
        threads_used: 0,
        winning_arm: None,
        routing: None,
        staging: StagingRecord {
            dir: None,
            cleaned_up: true,
            cleanup_error: None,
        },
        publication: PublicationRecord {
            destination_path: String::new(),
            commit_point_reached: false,
            published: false,
            output_sha256: None,
            output_bytes: None,
            ambiguous_termination: false,
            reconciliation_note: None,
        },
        operation_result_admitted: false,
    }
}

fn emit_stderr_failure(result: &OperationResult) {
    let summary = serde_json::json!({
        "status": result.status,
        "exit_code": result.exit_code,
        "reason": result.reason,
    });
    if let Ok(line) = serde_json::to_string(&summary) {
        write_stderr_line(&line);
    }
}

/// Writes one line to standard output and reports a closed or failing stream to the caller.
/// `println!` panics there, which would replace the operation's exit status after publication.
fn write_stdout_line(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Writes one diagnostic line to standard error; a closed stream is ignored.
fn write_stderr_line(text: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

/// Exit status when the final operation result could not be written to standard output.
/// A saved `--operation-result` file already carries the result, so the status stands.
/// Otherwise a published board, or a result that reported success, is left for the caller
/// to reconcile (exit 8); a failure keeps its own status.
fn exit_after_stdout_failure(result: &OperationResult, report_file_saved: bool) -> u8 {
    if report_file_saved {
        result.exit_code
    } else if result.publication.published
        || result.publication.commit_point_reached
        || result.exit_code == 0
    {
        OperationStatus::AmbiguousTermination.exit_code()
    } else {
        result.exit_code
    }
}

pub fn run_cli(args: &[OsString]) -> u8 {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--help" || arg == "-h" {
            let _ = write_stdout_line(USAGE_MSG);
            return 0;
        }
    }
    let config = match parse_cli_args(args) {
        Ok(c) => c,
        Err(msg) => {
            let result = usage_error_result(msg.clone());
            if let Ok(json_text) = serde_json::to_string_pretty(&result) {
                let _ = write_stdout_line(&json_text);
            }
            write_stderr_line(&format!("{msg}\n{USAGE_MSG}"));
            emit_stderr_failure(&result);
            return result.exit_code;
        }
    };

    let mut result = run_native(&config);
    let mut report_file_saved = false;
    if let Some(op_result_path) = &config.operation_result {
        if result.operation_result_admitted {
            match serde_json::to_vec_pretty(&result) {
                Ok(mut bytes) => {
                    bytes.push(b'\n');
                    let saved = atomic_hard_link_publish(
                        op_result_path,
                        &bytes,
                        &result.operation_id,
                        0o644,
                        || {},
                    );
                    report_file_saved = saved.is_ok();
                    if let Err(e) = saved {
                        if result.publication.published {
                            result.publication.ambiguous_termination = true;
                            result.status = OperationStatus::AmbiguousTermination;
                            result.exit_code = OperationStatus::AmbiguousTermination.exit_code();
                            let note = format!(
                                "destination board was published, but writing --operation-result {} failed: {e}",
                                op_result_path.display()
                            );
                            let combined = match result.publication.reconciliation_note.take() {
                                Some(prev) => format!("{prev}; {note}"),
                                None => note,
                            };
                            result.publication.reconciliation_note = Some(combined.clone());
                            result.reason = Some(combined);
                        } else {
                            result.status = if e.kind() == ErrorKind::AlreadyExists {
                                OperationStatus::DestinationExists
                            } else {
                                OperationStatus::PublicationRefused
                            };
                            result.exit_code = result.status.exit_code();
                            let write_err = format!(
                                "cannot write --operation-result {}: {e}",
                                op_result_path.display()
                            );
                            result.reason = Some(match result.reason.take() {
                                Some(prev) => format!("{write_err} (prior error: {prev})"),
                                None => write_err,
                            });
                        }
                    }
                }
                Err(e) => {
                    if result.publication.published {
                        result.publication.ambiguous_termination = true;
                        result.status = OperationStatus::AmbiguousTermination;
                        result.exit_code = 8;
                        let note = format!(
                            "destination board was published, but serializing --operation-result failed: {e}"
                        );
                        result.publication.reconciliation_note = Some(note.clone());
                        result.reason = Some(note);
                    } else {
                        result.status = OperationStatus::InternalError;
                        result.exit_code = 7;
                        result.reason = Some(format!("cannot serialize operation result: {e}"));
                    }
                }
            }
        }
    }

    match serde_json::to_string_pretty(&result) {
        Ok(json_text) => {
            if let Err(e) = write_stdout_line(&json_text) {
                let exit_code = exit_after_stdout_failure(&result, report_file_saved);
                let board = if result.publication.published {
                    "destination board was published; "
                } else {
                    ""
                };
                write_stderr_line(&format!(
                    "route-native (exit {exit_code}): {board}cannot write the operation result to standard output: {e}"
                ));
                return exit_code;
            }
        }
        Err(e) => {
            write_stderr_line(&format!("cannot serialize operation result: {e}"));
            return if result.publication.commit_point_reached || result.exit_code == 8 {
                8
            } else {
                7
            };
        }
    }
    if result.exit_code != 0 {
        if let Some(reason) = &result.reason {
            write_stderr_line(&format!(
                "route-native failed (exit {}): {reason}",
                result.exit_code
            ));
        }
        emit_stderr_failure(&result);
    }
    result.exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[cfg(target_os = "linux")]
    #[test]
    fn child_exit_and_pipe_eof_are_independent() {
        let run = |script: &str| {
            run_bounded_child(
                Path::new("/bin/sh"),
                &["-c".into(), script.into()],
                Instant::now() + Duration::from_secs(5),
                1024,
                None,
            )
        };
        let result = run("printf stdout; printf stderr >&2");
        assert!(result.succeeded());
        assert_eq!(result.record.stdout_bytes, 6);
        assert_eq!(result.record.stderr_bytes, 6);

        let closed = run("exec 1>&- 2>&-; sleep 0.02; exit 17");
        assert_eq!(closed.record.exit_code, Some(17));
        assert!(!closed.record.timed_out);
        assert!(!closed.succeeded());
    }

    fn make_stub_bridge(dir: &Path) -> PathBuf {
        let bridge = dir.join("stub_bridge.py");
        let script = r#"#!/usr/bin/env python3
import hashlib, json, os, pathlib, sys
cmd = sys.argv[1]
if cmd == "export":
    board, out = pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3])
    source_id = hashlib.sha256(board.read_bytes()).hexdigest()
    req = {
        "version": 1,
        "source_id": source_id,
        "layer": "F.Cu",
        "bounds": {"min": [0, 0], "max": [60, 60]},
        "rules": {"width_nm": 2, "clearance_nm": 1, "grid_nm": 10, "edge_clearance_nm": 0},
        "nets": [{"id": 1, "name": "A"}],
        "pads": [
            {"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [10, 10], "shape": {"kind": "circle", "radius_nm": 1}},
            {"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [50, 10], "shape": {"kind": "circle", "radius_nm": 1}}
        ],
        "tracks": [],
        "max_expansions": 1000
    }
    out.write_text(json.dumps(req, separators=(",", ":")))
elif cmd == "apply":
    board, plan_p, out = pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3]), pathlib.Path(sys.argv[4])
    req_idx = sys.argv.index("--request") + 1
    rep_idx = sys.argv.index("--validation-report") + 1
    req_bytes = pathlib.Path(sys.argv[req_idx]).read_bytes()
    plan = json.loads(plan_p.read_text())
    cand = board.read_bytes() + b"\n; routed"
    out.write_bytes(cand)
    report = {
        "schema": "kicad-route/native-apply-report/1",
        "version": 1,
        "source_id": hashlib.sha256(board.read_bytes()).hexdigest(),
        "request_sha256": hashlib.sha256(req_bytes).hexdigest(),
        "candidate_sha256": hashlib.sha256(cand).hexdigest(),
        "candidate_bytes": len(cand),
        "before_unconnected_count": 1,
        "after_unconnected_count": 0,
        "before_violation_count": 0,
        "after_violation_count": 0,
        "introduced_violation_count": 0,
        "added_track_count": len(plan["added_tracks"]),
        "kicad_version": "stub"
    }
    pathlib.Path(sys.argv[rep_idx]).write_text(json.dumps(report))
"#;
        fs::write(&bridge, script).unwrap();
        bridge
    }

    fn test_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kicad-orch-unit-{}-{}-{id}",
            std::process::id(),
            tag
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_config(dir: &Path, bridge: &Path) -> OperationConfig {
        let source = dir.join("board.kicad_pcb");
        let rules = dir.join("rules.json");
        let output = dir.join("out.kicad_pcb");
        fs::write(&source, b"(kicad_pcb)").unwrap();
        fs::write(&rules, b"{}").unwrap();
        OperationConfig {
            source,
            output,
            rules: Some(rules),
            project: None,
            limits: None,
            max_expansions: 1000,
            operation_result: None,
            save_request: None,
            native_bridge: Some(bridge.to_path_buf()),
            python: PathBuf::from("/usr/bin/python3"),
            timeout_ms: 15_000,
            max_child_output_bytes: DEFAULT_MAX_CHILD_OUTPUT_BYTES,
            pour_area_loss: None,
            pour_min_spokes: None,
            threads: 1,
            bridge_mode: BridgeMode::Auto,
            routing_options: crate::model::RoutingOptions::default(),
        }
    }

    static UNIT_SIGNAL_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn prepared_pour_sends_one_candidate_and_retains_child_failures() {
        use std::os::unix::ffi::OsStringExt;
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_dir("pour-pipe");
        let bridge = dir.join("pipe.py");
        let config = base_config(&dir, &bridge);
        let candidate = dir.join(OsString::from_vec(b"new\nboard-\xff.kicad_pcb".to_vec()));
        for code in [0, 2] {
            fs::write(
                &bridge,
                if code == 0 {
                    "import sys, pathlib\nassert sys.argv[-1] == '--wait-for-boards'\npathlib.Path(sys.argv[4]).write_bytes(sys.stdin.buffer.read())"
                } else {
                    "import sys\nsys.exit(2)"
                },
            )
            .unwrap();
            let (outcome, output) = thread::scope(|scope| {
                let mut worker = pour::Prepared::start(
                    scope,
                    &config,
                    &bridge,
                    config.source.clone(),
                    None,
                    &dir,
                    Instant::now() + Duration::from_secs(10),
                    None,
                )
                .unwrap();
                worker.ready();
                worker.finish(&config.source, &candidate).unwrap()
            });
            assert_eq!(outcome.record.exit_code, Some(code));
            if code == 0 {
                let expected = [b"R".as_slice(), candidate.as_os_str().as_encoded_bytes()].concat();
                assert_eq!(fs::read(&output).unwrap(), expected);
                fs::remove_file(output).unwrap();
            } else {
                assert!(!output.exists());
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repair_overlap_keeps_to_idle_threads_and_respects_rule_probes() {
        for (threads, eligible, expected) in [
            (1, 1, false),
            (2, 0, false),
            (2, 1, true),
            (2, 2, false),
            (3, 2, true),
            (3, 4, false),
            (4, 7, true),
        ] {
            assert_eq!(overlap_repair(threads, false, eligible), expected);
            assert!(!overlap_repair(threads, true, eligible));
        }
        let serial = prefer_with_repair(
            false,
            || Ok(None),
            |_| -> () { panic!("unexpected speculative check") },
        )
        .unwrap();
        assert_eq!(serial, (None, None));
    }

    #[test]
    fn rejected_alternates_preserve_the_repair_result_including_errors() {
        for check in [Ok(47), Err("DRC rejected the repaired board")] {
            let result = prefer_with_repair(
                true,
                || Ok(None),
                |stop| {
                    assert!(!stop.load(Ordering::Acquire));
                    check
                },
            )
            .unwrap();
            assert_eq!(result, (None, Some(check)));
        }
    }

    #[test]
    fn preferred_board_or_error_cancels_and_joins_only_the_repair() {
        for preferred in [
            Ok(Some(vec![9, 17])),
            Err((OperationStatus::Cancelled, "stop".into())),
        ] {
            let (started, ready) = std::sync::mpsc::channel();
            let observed = AtomicBool::new(false);
            let timeout = Duration::from_secs(10);
            let result = prefer_with_repair(
                true,
                || {
                    ready.recv_timeout(timeout).unwrap();
                    preferred.clone()
                },
                |stop| {
                    started.send(()).unwrap();
                    let deadline = Instant::now() + timeout;
                    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                        thread::yield_now();
                    }
                    observed.store(stop.load(Ordering::Acquire), Ordering::Release);
                    41
                },
            );
            assert_eq!(result, preferred.map(|alt| (alt, None)));
            assert!(observed.load(Ordering::Acquire));
        }
    }

    #[cfg(unix)]
    #[test]
    fn abandoned_pour_stops_even_if_the_child_does_not_read_stdin() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let abandoned = AtomicBool::new(true);
        let result = run_bounded_child_with_env(
            Path::new("/usr/bin/python3"),
            &["-c".into(), "import signal; signal.pause()".into()],
            Instant::now() + Duration::from_secs(10),
            DEFAULT_MAX_CHILD_OUTPUT_BYTES,
            None,
            &[],
            Stdio::null(),
            Some(&abandoned),
        );
        assert!(result.record.cancelled);
        assert!(!result.record.timed_out);
        assert!(cancellation_signal().is_none());
    }

    #[test]
    fn operation_ids_are_unique_nonces() {
        let a = generate_operation_id();
        let b = generate_operation_id();
        assert_ne!(a, b);
        assert!(a.len() > 32);
    }

    #[test]
    fn pre_commit_panic_cleans_staging_and_leaves_no_destination() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_dir("pre-panic");
        let bridge = make_stub_bridge(&dir);
        let cfg = base_config(&dir, &bridge);
        let hooks = CommitHooks {
            before_commit: Some(Box::new(|| panic!("injected pre-commit panic"))),
            after_commit: None,
        };
        let res = run_native_with_hooks(&cfg, Some(hooks));
        assert_eq!(res.status, OperationStatus::InternalError);
        assert_eq!(res.exit_code, 7);
        assert!(!res.publication.commit_point_reached);
        assert!(!res.publication.published);
        assert!(!res.publication.ambiguous_termination);
        assert!(!cfg.output.exists());
        assert!(res.staging.cleaned_up);
        assert!(!Path::new(res.staging.dir.as_deref().unwrap()).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn destination_companions_are_checked_on_both_sides_of_publication() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        for (case, after_commit, remove_matching) in [
            ("rules-appeared", false, false),
            ("project-removed", false, true),
            ("rules-changed-after-link", true, false),
        ] {
            let dir = test_dir(case);
            let cfg = base_config(&dir, &make_stub_bridge(&dir));
            let dest_project = cfg.output.with_extension("kicad_pro");
            if remove_matching {
                let project = br#"{"meta":{"version":3}}"#;
                fs::write(cfg.source.with_extension("kicad_pro"), project).unwrap();
                fs::write(&dest_project, project).unwrap();
            }
            let change = || {
                if remove_matching {
                    fs::remove_file(&dest_project).unwrap();
                } else {
                    fs::write(&dest_project, b"{}").unwrap();
                }
            };
            let mut hooks = CommitHooks {
                before_commit: None,
                after_commit: None,
            };
            if after_commit {
                hooks.after_commit = Some(Box::new(change));
            } else {
                hooks.before_commit = Some(Box::new(change));
            }
            let res = run_native_with_hooks(&cfg, Some(hooks));
            let expected = if after_commit {
                OperationStatus::AmbiguousTermination
            } else {
                OperationStatus::PublicationRefused
            };
            assert_eq!(res.status, expected, "{case}: {:?}", res.reason);
            assert_eq!(res.publication.published, after_commit);
            assert_eq!(res.publication.ambiguous_termination, after_commit);
            assert_eq!(cfg.output.exists(), after_commit);
            assert!(res.reason.unwrap().contains("destination companion"));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn unlinked_board_rolls_back_its_new_footprint_table_and_preserves_existing_table() {
        for incumbent in [false, true] {
            let dir = test_dir("library-rollback");
            let output = dir.join("routed.kicad_pcb");
            let table = dir.join("fp-lib-table");
            let stage = dir.join("private");
            fs::create_dir(&stage).unwrap();
            let candidate = stage.join("routed.kicad_pcb");
            fs::write(&candidate, b"board").unwrap();
            let contents: &[u8] = b"(fp_lib_table (version 7))";
            if incumbent {
                fs::write(&table, contents).unwrap();
            }
            let publication =
                companions::Publication::lock(&output, Instant::now() + Duration::from_secs(5))
                    .unwrap();
            let existing =
                companions::inspect(&output, None, None, Some(contents), Default::default())
                    .unwrap();
            companions::install(&candidate, &output, None, None, Some(contents), existing).unwrap();
            assert_eq!(fs::read(&table).unwrap(), contents);
            fs::write(&output, b"incumbent board").unwrap();
            assert_eq!(
                fs::hard_link(&candidate, &output).unwrap_err().kind(),
                ErrorKind::AlreadyExists
            );
            publication.rollback_unlinked_board(&stage).unwrap();
            assert_eq!(fs::read(&output).unwrap(), b"incumbent board");
            assert_eq!(table.exists(), incumbent);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn post_commit_panic_preserves_destination_and_reports_ambiguous() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_dir("post-panic");
        let bridge = make_stub_bridge(&dir);
        let cfg = base_config(&dir, &bridge);
        let hooks = CommitHooks {
            before_commit: None,
            after_commit: Some(Box::new(|| panic!("injected post-commit panic"))),
        };
        let res = run_native_with_hooks(&cfg, Some(hooks));
        assert_eq!(res.status, OperationStatus::AmbiguousTermination);
        assert_eq!(res.exit_code, 8);
        assert!(res.publication.commit_point_reached);
        assert!(res.publication.published);
        assert!(res.publication.ambiguous_termination);
        assert!(cfg.output.exists());
        assert!(res.staging.cleaned_up);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_commit_signal_preserves_destination_and_reports_ambiguous() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_dir("post-sig");
        let bridge = make_stub_bridge(&dir);
        let cfg = base_config(&dir, &bridge);
        let hooks = CommitHooks {
            before_commit: None,
            #[cfg(unix)]
            after_commit: Some(Box::new(|| {
                CANCEL_SIGNAL.store(unix_sys::SIGTERM, Ordering::SeqCst);
            })),
            #[cfg(not(unix))]
            after_commit: None,
        };
        let res = run_native_with_hooks(&cfg, Some(hooks));
        #[cfg(unix)]
        {
            CANCEL_SIGNAL.store(0, Ordering::SeqCst);
            assert_eq!(res.status, OperationStatus::AmbiguousTermination);
            assert_eq!(res.exit_code, 8);
            assert!(res.publication.commit_point_reached);
            assert!(res.publication.published);
            assert!(res.publication.ambiguous_termination);
            assert!(cfg.output.exists());
            assert!(res.staging.cleaned_up);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn signal_guard_ref_count_and_sig_ign_preservation() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prev = unsafe { unix_sys::signal(unix_sys::SIGTERM, unix_sys::SIG_IGN) };
        CANCEL_SIGNAL.store(0, Ordering::SeqCst);

        let g1 = SignalGuard::acquire();
        {
            let st = SIGNAL_STATE.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(st.ref_count, 1);
            assert!(st.prev_sigterm.is_none());
        }
        let g2 = SignalGuard::acquire();
        {
            let st = SIGNAL_STATE.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(st.ref_count, 2);
        }
        unsafe {
            let _ = unix_sys::kill(std::process::id() as std::ffi::c_int, unix_sys::SIGTERM);
        }
        assert_eq!(CANCEL_SIGNAL.load(Ordering::SeqCst), 0);

        drop(g2);
        {
            let st = SIGNAL_STATE.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(st.ref_count, 1);
        }
        drop(g1);
        {
            let st = SIGNAL_STATE.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(st.ref_count, 0);
        }

        let after = unsafe { unix_sys::signal(unix_sys::SIGTERM, prev) };
        assert_eq!(after, unix_sys::SIG_IGN);
        CANCEL_SIGNAL.store(0, Ordering::SeqCst);
    }

    #[test]
    fn measured_draft_rejection_preserves_the_failed_baseline_and_reports_both_costs() {
        use measured_refill::Measured;
        let mut evidence = ValidationEvidence {
            reference: None,
            checked: None,
            measured_route: false,
            apply_started: None,
        };
        let mut result = usage_error_result("test".into());
        let previous = || {
            let mut output = crate::model::Output::failure(
                "source".into(),
                crate::Failure::new(Status::WorkExhausted, "baseline limit"),
            );
            output.work_used = 123;
            output.expanded_states = 11;
            crate::PortfolioOutcome {
                output,
                threads_used: 7,
                winning_arm: None,
                alternates: vec![],
            }
        };
        let mut draft = summarize_routing(&previous().output);
        draft.expanded_states = 5;
        draft.work_used = 67;
        result.routing = Some(draft);
        let rejected = || Ok(Some(Measured::RejectedDraft("new clearance error".into())));
        let kept = NativeRouteStage::finish_measurement(
            rejected(),
            Some(previous()),
            Duration::from_millis(19),
            8,
            &mut evidence,
            &mut result,
        )
        .unwrap()
        .unwrap();
        assert_eq!(kept.output.status, Status::WorkExhausted);
        assert_eq!(
            (kept.output.expanded_states, kept.output.work_used),
            (11, 123)
        );
        assert_eq!(kept.output.reason.as_deref(), Some("baseline limit"));
        assert!(kept.winning_arm.is_none() && kept.alternates.is_empty());
        assert!(!evidence.measured_route);
        let phase = result.phases.last().unwrap();
        assert_eq!(phase.phase, "measured_islands");
        assert_eq!(phase.status, "failed");
        assert_eq!(phase.elapsed_ms, 19);
        assert_eq!(
            phase.detail.as_deref(),
            Some("NativeValidationFailed, 5 expansions, 67 work, new clearance error")
        );

        // A single strategy has no separate baseline to retain.
        assert_eq!(
            NativeRouteStage::finish_measurement(
                rejected(),
                None,
                Duration::ZERO,
                1,
                &mut evidence,
                &mut result,
            )
            .unwrap_err()
            .0,
            OperationStatus::NativeValidationFailed
        );
        for status in [
            OperationStatus::NativeValidationFailed,
            OperationStatus::ChildProcessError,
            OperationStatus::Cancelled,
            OperationStatus::OperationTimeout,
            OperationStatus::AdmissionExceeded,
        ] {
            let failure = (status, "operation failed".to_owned());
            assert_eq!(
                NativeRouteStage::finish_measurement(
                    Err(failure.clone()),
                    Some(previous()),
                    Duration::ZERO,
                    8,
                    &mut evidence,
                    &mut result,
                )
                .unwrap_err(),
                failure
            );
        }
    }

    #[test]
    fn rust_route_cancel_beats_work_exhausted_and_emits_failed_phase() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_dir("cancel-vs-work");
        let bridge = make_stub_bridge(&dir);
        let cfg = base_config(&dir, &bridge);
        let mut res = usage_error_result("init".to_owned());
        let source_bytes = b"(kicad_pcb)";
        let source_sha = sha256_hex(source_bytes);
        let req = serde_json::json!({
            "version": 1,
            "source_id": source_sha,
            "layer": "F.Cu",
            "bounds": {"min": [0, 0], "max": [60, 60]},
            "rules": {"width_nm": 2, "clearance_nm": 1, "grid_nm": 10, "edge_clearance_nm": 0},
            "nets": [{"id": 1, "name": "A"}],
            "pads": [
                {"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [10, 10], "shape": {"kind": "circle", "radius_nm": 1}},
                {"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [50, 10], "shape": {"kind": "circle", "radius_nm": 1}}
            ],
            "tracks": [],
            "max_expansions": 1000,
            "limits": {"max_work": 0}
        });
        let req_bytes = serde_json::to_vec(&req).unwrap();
        let req_sha = sha256_hex(&req_bytes);
        let deadline = Instant::now() + Duration::from_secs(10);

        #[cfg(unix)]
        {
            CANCEL_SIGNAL.store(0, Ordering::SeqCst);
            let mut hook = || {
                CANCEL_SIGNAL.store(unix_sys::SIGTERM, Ordering::SeqCst);
            };
            let err = phase_rust_route_with_hook(
                &req_bytes,
                &req_sha,
                &source_sha,
                &dir,
                deadline,
                1,
                &mut res,
                Some(&mut hook),
            )
            .unwrap_err();
            CANCEL_SIGNAL.store(0, Ordering::SeqCst);
            assert_eq!(err.0, OperationStatus::Cancelled);
            assert_eq!(res.routing.as_ref().unwrap().status, "work_exhausted");
            assert_eq!(res.phases.last().unwrap().phase, "rust_route");
            assert_eq!(res.phases.last().unwrap().status, "failed");
        }
        let _ = cfg;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_binary_identity_cached_and_native_export_deadline_emits_failed_phase() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id_a = compute_binary_identity();
        let id_b = compute_binary_identity();
        assert_eq!(id_a.name, id_b.name);
        assert_eq!(id_a.binary_sha256, id_b.binary_sha256);

        let dir = test_dir("expired-export");
        let bridge = make_stub_bridge(&dir);
        let cfg = base_config(&dir, &bridge);
        let admitted = AdmittedInputs {
            destination_companions: companions::Present::default(),
            footprint_table: None,
            source_path: PathBuf::from("source.kicad_pcb"),
            bridge_path: bridge,
            bridge_is_stock: false,
            source_bytes: b"(kicad_pcb)".to_vec(),
            source_sha256: sha256_hex(b"(kicad_pcb)"),
            rules_bytes: Some(b"{}".to_vec()),
            project_bytes: None,
            dru_bytes: None,
            limits_bytes: None,
        };
        let mut res = usage_error_result("init".to_owned());
        let expired = Instant::now() - Duration::from_millis(1);
        let mut hooks = None;
        let err = execute_staged_phases(
            &cfg,
            "op-expired",
            expired,
            &admitted,
            &dir,
            None,
            &cfg.source,
            cfg.rules.as_deref(),
            None,
            None,
            &mut res,
            &mut hooks,
        )
        .unwrap_err();
        assert_eq!(err.0, OperationStatus::OperationTimeout);
        assert_eq!(res.phases.len(), 1);
        assert_eq!(res.phases[0].phase, "native_export");
        assert_eq!(res.phases[0].status, "failed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn admit_source_rejects_mid_read_symlink_retarget_and_inode_swap() {
        let dir = test_dir("toctou-source");
        let clean_a = dir.join("clean_a.kicad_pcb");
        let clean_b = dir.join("clean_b.kicad_pcb");
        fs::write(&clean_a, b"(kicad_pcb a)").unwrap();
        fs::write(&clean_b, b"(kicad_pcb b)").unwrap();

        // Case A: symlink retarget between read and post-read canonicalization
        let link = dir.join("link.kicad_pcb");
        std::os::unix::fs::symlink(&clean_a, &link).unwrap();
        let mut res_a = usage_error_result("toctou-a".to_owned());
        let mut retarget_hook = || {
            let tmp = dir.join(".link.tmp");
            std::os::unix::fs::symlink(&clean_b, &tmp).unwrap();
            fs::rename(&tmp, &link).unwrap();
        };
        let err_a =
            admit_source_board_with_hook(&link, &mut res_a, Some(&mut retarget_hook)).unwrap_err();
        assert_eq!(err_a.0, OperationStatus::Invalid);
        assert!(err_a.1.contains("changed during read"), "got: {}", err_a.1);

        // Case B: same-path inode replacement via atomic rename
        let target = dir.join("target.kicad_pcb");
        let replacement = dir.join("replacement.kicad_pcb");
        fs::write(&target, b"(kicad_pcb v1)").unwrap();
        fs::write(&replacement, b"(kicad_pcb v2)").unwrap();
        let mut res_b = usage_error_result("toctou-b".to_owned());
        let mut swap_hook = || {
            fs::rename(&replacement, &target).unwrap();
        };
        let err_b =
            admit_source_board_with_hook(&target, &mut res_b, Some(&mut swap_hook)).unwrap_err();
        assert_eq!(err_b.0, OperationStatus::Invalid);
        assert!(
            err_b.1.contains("device/inode mismatch"),
            "got: {}",
            err_b.1
        );

        // Case C: sidecar created after read
        let plain = dir.join("plain.kicad_pcb");
        fs::write(&plain, b"(kicad_pcb plain)").unwrap();
        let mut res_c = usage_error_result("toctou-c".to_owned());
        let mut sidecar_hook = || {
            fs::write(plain.with_extension("kicad_pro"), b"{}").unwrap();
        };
        let err_c =
            admit_source_board_with_hook(&plain, &mut res_c, Some(&mut sidecar_hook)).unwrap_err();
        assert_eq!(err_c.0, OperationStatus::Invalid);
        assert!(res_c.source.sidecar_check.kicad_pro_present);
        assert!(err_c.1.contains("appeared during read"), "got: {}", err_c.1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn check_source_sidecars_rejects_symlink_loop_and_excessive_hops() {
        let dir = test_dir("symlink-hops");
        let real = dir.join("real.kicad_pcb");
        fs::write(&real, b"(kicad_pcb)").unwrap();

        let mut prev = real.clone();
        for i in 0..=MAX_SYMLINK_HOPS {
            let link = dir.join(format!("hop_{i}.kicad_pcb"));
            std::os::unix::fs::symlink(&prev, &link).unwrap();
            prev = link;
        }
        let (check, res) = check_source_sidecars(&prev, None);
        assert!(!check.passed);
        let err = res.unwrap_err();
        assert_eq!(err.0, OperationStatus::Invalid);
        assert!(
            err.1.contains("too many symbolic link levels"),
            "got: {}",
            err.1
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_parses_all_m4_diff_pair_and_length_group_flags() {
        let args: Vec<OsString> = vec![
            "src.kicad_pcb",
            "out.kicad_pcb",
            "--diff-pairs",
            "auto",
            "--pair-layers",
            "F.Cu",
            "In2.Cu",
            "B.Cu",
            "--no-short-pair-deferral",
            "--diff-pair-intra-match",
            "--length-match-tolerance",
            "0.05",
            "--meander-amplitude",
            "1.5",
            "--length-match-group",
            "DQ0",
            "DQ1",
            "--length-match-group-json",
            "[\"-DQ2\",\"DQ3\"]",
            "--group-match-tolerance",
            "0.1",
            "--group-delay-tolerance",
            "1.25",
            "--group-meander-amplitude",
            "3.0",
            "--group-meander-spacing",
            "2.5",
            "--pair-impedance",
            "100",
            "--impedance-tolerance",
            "10",
            "--impedance-reference",
            "GND",
            "--impedance-uncoupled",
            "3.0",
            "--protect",
            "existing",
            "--nets",
            "A_P",
            "A_N",
            "!CLK*",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let cfg = parse_cli_args(&args).expect("all 18 M4 flags should parse");
        let ro = &cfg.routing_options;
        assert_eq!(ro.diff_pairs_mode, Some(crate::model::DiffPairsMode::Auto));
        assert_eq!(ro.pair_layers, vec!["F.Cu", "In2.Cu", "B.Cu"]);
        assert!(ro.no_short_pair_deferral);
        assert!(ro.intra_match);
        assert_eq!(ro.length_match_tolerance_nm, Some(50_000));
        assert_eq!(ro.meander_amplitude_nm, Some(1_500_000));
        assert_eq!(ro.length_match_groups.len(), 2);
        assert_eq!(ro.length_match_groups[0].members, vec!["DQ0", "DQ1"]);
        assert_eq!(ro.length_match_groups[1].members, vec!["-DQ2", "DQ3"]);
        assert_eq!(ro.group_match_tolerance_nm, Some(100_000));
        assert_eq!(ro.group_delay_tolerance_as, Some(1_250_000));
        assert_eq!(ro.group_meander_amplitude_nm, Some(3_000_000));
        assert_eq!(ro.group_meander_spacing_widths, Some(2.5));
        assert_eq!(ro.pair_impedance_ohm, Some(100.0));
        assert_eq!(ro.impedance_tolerance_pct, Some(10.0));
        assert_eq!(ro.impedance_reference.as_deref(), Some("GND"));
        assert_eq!(ro.impedance_uncoupled_nm, Some(3_000_000));
        assert_eq!(ro.protect_mode, Some(crate::model::ProtectMode::Existing));
        assert_eq!(ro.net_filters, vec!["A_P", "A_N", "!CLK*"]);
    }

    #[test]
    fn cli_usage_exposes_supported_routing_options() {
        for flag in [
            "--diff-pairs",
            "--pair-layers",
            "--no-short-pair-deferral",
            "--diff-pair-intra-match",
            "--length-match-tolerance",
            "--meander-amplitude",
            "--length-match-group",
            "--length-match-group-json",
            "--group-match-tolerance",
            "--group-delay-tolerance",
            "--group-meander-amplitude",
            "--group-meander-spacing",
            "--pair-impedance",
            "--impedance-tolerance",
            "--impedance-reference",
            "--impedance-uncoupled",
            "--ac-couple-chain-json",
            "--ac-match-tolerance",
            "--ac-meander-amplitude",
            "--bus",
            "--layer-policy-json",
            "--bus-detection-radius",
            "--bus-attraction-radius",
            "--bus-attraction-bonus",
            "--bus-min-nets",
            "--protect",
            "--nets",
        ] {
            assert!(USAGE_MSG.contains(flag), "missing CLI flag {flag}");
        }
    }

    #[test]
    fn invalid_layer_policy_is_rejected_before_loading_a_board() {
        for raw in [
            r#"{"signal_layers":[]}"#,
            r#"{"signal_layers":["F.Cu","F.Cu"]}"#,
            r#"{"signal_layers":["F.Cu"],"per_net_signal_layers":{"N":["B.Cu"]}}"#,
            r#"{"signal_layers":["F.Cu"],"layer_costs":[0.5]}"#,
            r#"{"signal_layers":["F.Cu","B.Cu"],"layer_costs":[1]}"#,
        ] {
            let args =
                ["x.kicad_pcb", "out.kicad_pcb", "--layer-policy-json", raw].map(OsString::from);
            assert!(parse_cli_args(&args).is_err(), "{raw}");
        }
    }

    #[test]
    fn explicit_grid_selects_only_the_search_pitch() {
        let args = |pitch: &str| {
            vec![
                "source.kicad_pcb".into(),
                "out.kicad_pcb".into(),
                "--grid-step".into(),
                OsString::from(pitch),
            ]
        };
        for invalid in ["NaN", "0", "-1", "0.0000009", "101"] {
            assert!(parse_cli_args(&args(invalid)).is_err());
        }
        let config = parse_cli_args(&args("0.025")).unwrap();
        let fixture = include_bytes!("../tests/fixtures/multiterminal-native-two-nets.json");
        let mut input: Input = serde_json::from_slice(fixture).unwrap();
        let original = crate::Engine::new(input.clone()).unwrap();
        input.routing_options = Some(config.routing_options);
        let selected = crate::Engine::new(input.clone()).unwrap();
        assert_eq!(selected.input().rules.grid_nm, 25_000);
        assert_ne!(
            original.input().rules.grid_nm,
            selected.input().rules.grid_nm
        );
        assert_eq!(
            serde_json::to_value(original.effective_rules()).unwrap(),
            serde_json::to_value(selected.effective_rules()).unwrap()
        );
        input.rules.grid_nm = 0;
        assert!(crate::Engine::new(input).is_err());
    }

    #[test]
    fn bus_cli_checks_units_ranges_and_opt_in_before_routing() {
        let parse = |flags: &[&str]| {
            let mut args = vec![
                OsString::from("src.kicad_pcb"),
                OsString::from("out.kicad_pcb"),
            ];
            args.extend(flags.iter().map(OsString::from));
            parse_cli_args(&args).map(|cfg| cfg.routing_options.bus)
        };
        assert_eq!(parse(&[]).unwrap(), None);
        assert_eq!(
            parse(&["--bus"]).unwrap(),
            Some(crate::model::BusOptions::default())
        );
        let config = parse(&[
            "--bus-detection-radius",
            "0.25",
            "--bus",
            "--bus-attraction-radius=0.000001",
            "--bus-attraction-bonus",
            "0",
            "--bus-min-nets=3",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                config.detection_radius_nm,
                config.attraction_radius_nm,
                config.attraction_bonus,
                config.min_nets
            ),
            (250_000, 1, 0, 3)
        );
        for flags in [
            vec!["--bus-min-nets=2"],
            vec!["--bus", "--bus"],
            vec!["--bus=1"],
            vec!["--bus", "--bus-attraction-radius=NaN"],
            vec!["--bus", "--bus-detection-radius=0.0000009"],
            vec!["--bus", "--bus-detection-radius=9223372036854.775808"],
            vec!["--bus", "--bus-min-nets=1"],
            vec!["--bus", "--bus-attraction-bonus=-1"],
            vec![
                "--bus",
                "--bus-attraction-radius=1",
                "--bus-attraction-radius=2",
            ],
        ] {
            assert!(parse(&flags).is_err(), "accepted {flags:?}");
        }
        let fixture = include_bytes!("../tests/fixtures/multiterminal-native-two-nets.json");
        let mut input: Input = serde_json::from_slice(fixture).unwrap();
        input.routing_options = Some(crate::model::RoutingOptions {
            bus: Some(crate::model::BusOptions {
                detection_radius_nm: 0,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(input.validate().unwrap_err().status, Status::Invalid);
    }

    #[test]
    fn cli_parses_ac_couple_chain_flags_and_rejects_malformed() {
        let args: Vec<OsString> = vec![
            "src.kicad_pcb",
            "out.kicad_pcb",
            "--diff-pairs",
            "auto",
            "--ac-couple-chain-json",
            "[\"C1\",\"C2\"]",
            "--ac-couple-chain-json",
            "[\"C3\",\"C4\"]",
            "--ac-match-tolerance",
            "0.1",
            "--ac-meander-amplitude",
            "3",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let cfg = parse_cli_args(&args).expect("AC chain flags should parse");
        assert_eq!(
            cfg.routing_options.ac_couple_chains,
            vec![
                vec!["C1".to_owned(), "C2".to_owned()],
                vec!["C3".to_owned(), "C4".to_owned()]
            ]
        );
        assert_eq!(cfg.routing_options.ac_match_tolerance_nm, Some(100_000));
        assert_eq!(cfg.routing_options.ac_meander_amplitude_nm, Some(3_000_000));

        for bad in [
            vec![
                "src.kicad_pcb",
                "out.kicad_pcb",
                "--ac-couple-chain-json",
                "not json",
            ],
            vec![
                "src.kicad_pcb",
                "out.kicad_pcb",
                "--ac-couple-chain-json",
                "{}",
            ],
            vec![
                "src.kicad_pcb",
                "out.kicad_pcb",
                "--ac-match-tolerance",
                "0",
            ],
            vec![
                "src.kicad_pcb",
                "out.kicad_pcb",
                "--ac-meander-amplitude",
                "-1",
            ],
        ] {
            let os: Vec<OsString> = bad.into_iter().map(OsString::from).collect();
            assert!(parse_cli_args(&os).is_err());
        }
    }

    #[test]
    fn cli_parses_threads_and_bridge_mode_and_stock_hash() {
        let _guard = UNIT_SIGNAL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let args = |extra: &[&str]| -> Vec<OsString> {
            let mut v = vec!["src.kicad_pcb", "out.kicad_pcb"];
            v.extend_from_slice(extra);
            v.into_iter().map(OsString::from).collect()
        };
        let cfg_auto = parse_cli_args(&args(&["--threads", "auto", "--bridge-mode", "auto"]))
            .expect("auto flags should parse");
        assert!((1..=8).contains(&cfg_auto.threads));
        assert_eq!(cfg_auto.bridge_mode, BridgeMode::Auto);

        let cfg_num = parse_cli_args(&args(&["--threads", "3", "--bridge-mode", "rust"]))
            .expect("explicit flags should parse");
        assert_eq!(cfg_num.threads, 3);
        assert_eq!(cfg_num.bridge_mode, BridgeMode::Rust);

        let cfg_py = parse_cli_args(&args(&["--bridge-mode=python", "--threads=2"]))
            .expect("inline flags should parse");
        assert_eq!(cfg_py.threads, 2);
        assert_eq!(cfg_py.bridge_mode, BridgeMode::Python);

        for bad in [
            vec!["--threads", "0"],
            vec!["--threads", "-1"],
            vec!["--threads", "bogus"],
            vec!["--threads", "1", "--threads", "2"],
            vec!["--bridge-mode", "cpp"],
            vec!["--bridge-mode", "auto", "--bridge-mode", "rust"],
        ] {
            assert!(parse_cli_args(&args(&bad)).is_err(), "{bad:?}");
        }
        assert_eq!(stock_bridge_sha256(), sha256_hex(STOCK_NATIVE_BRIDGE_BYTES));
    }

    #[test]
    fn source_refill_distinguishes_zones_from_teardrops() {
        for (item, copper, drops) in [
            ("", false, false),
            ("(zone (keepout))", false, false),
            ("(zone (polygon))", true, false),
            ("(zone (attr teardrop))", false, true),
            ("(zone (attr (teardrop (type padvia))))", false, true),
            ("(zone (teardrop)) (zone (polygon))", true, true),
            ("(general (legacy_teardrops yes))", false, true),
            ("(footprint (zone (attr teardrop)))", false, true),
            ("(footprint (pad (teardrops yes)))", false, true),
            ("(footprint (pad (teardrops (enabled no))))", false, false),
            ("(via (teardrops (enabled yes)))", false, true),
            ("(via (teardrops no)) (zone (polygon))", true, false),
            ("(via (teardrops yes (enabled no)))", false, false),
            ("(gr_text \"(zone (attr teardrop))\")", false, false),
        ] {
            let text = format!("(kicad_pcb {item})");
            let root = parse_single_root(&text, false).unwrap();
            let refill = export::SourceRefill::from_root(&root);
            assert_eq!(refill.copper_zones, copper, "{item}");
            assert_eq!(refill.teardrops, drops, "{item}");
            assert_eq!(refill.needed(), copper || drops, "{item}");
        }
    }

    #[test]
    fn detects_attr_teardrop_atom_syntax_in_zones() {
        let board = br#"(kicad_pcb
            (version 20240108)
            (generator "pcbnew")
            (layers (0 "F.Cu" signal) (31 "B.Cu" signal))
            (net 0 "")
            (net 1 "SIGNAL")
            (net 2 "OBSTACLE")
            (zone (net 2) (net_name "OBSTACLE") (layer "F.Cu") (attr teardrop) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))
        )"#;
        let root = parse_single_root(std::str::from_utf8(board).unwrap(), false).unwrap();
        assert!(export::SourceRefill::from_root(&root).teardrops);
        let selected: BTreeSet<String> = ["SIGNAL".to_owned()].into_iter().collect();
        let outside = detect_unselected_teardrop_nets(board, &selected).unwrap();
        assert_eq!(outside, vec!["OBSTACLE".to_owned()]);
    }
}
