//! Dispatch thresholds share the cost of first device use across kernels.
//! A warm context is a performance hint. Every device failure falls back
//! to the corresponding CPU operation.
use std::sync::atomic::{AtomicBool, Ordering};

static WARM: AtomicBool = AtomicBool::new(false);

pub(crate) fn warm() -> bool {
    WARM.load(Ordering::Relaxed)
}

pub(crate) fn mark_warm() {
    WARM.store(true, Ordering::Relaxed);
}

pub(crate) fn use_device(automatic: bool) -> bool {
    match std::env::var_os("KICAD_ROUTE_CUDA").as_deref() {
        Some(v) if v == "off" => false,
        Some(v) if v == "force" => true,
        _ => automatic,
    }
}

// Only opt-in jobs pay for context startup during the source refill.
// Join even on an early failure to avoid background work after return.
pub(crate) fn during_reference<T>(threads: usize, reference: impl FnOnce() -> T) -> T {
    if threads < 2
        || warm()
        || std::env::var_os("KICAD_ROUTE_CUDA").as_deref() != Some("prewarm".as_ref())
    {
        return reference();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new().spawn_scoped(scope, || {
            unsafe extern "C" {
                fn route_warm() -> i32;
            }
            // SAFETY: initializes the default device. No pointers cross the ABI.
            let status = unsafe { route_warm() };
            if status == 0 {
                mark_warm();
            }
            if std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
                eprintln!("route_warm device_status={status}");
            }
        });
        let result = reference();
        if let Ok(worker) = handle {
            let _ = worker.join();
        }
        result
    })
}

// A guard lives on the current solver thread through unwinding. No CUDA
// initialization occurs until the first eligible device batch.
pub(crate) struct Workspace(std::marker::PhantomData<*mut ()>);

impl Workspace {
    pub(crate) fn enter() -> Self {
        unsafe extern "C" {
            fn route_begin_workspace();
        }
        // SAFETY: opens one thread-local scope, balanced by Drop.
        unsafe { route_begin_workspace() };
        Self(std::marker::PhantomData)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn route_end_workspace() -> i32;
        }
        // SAFETY: the guard cannot leave its originating thread. Device
        // routines synchronize all their work before returning.
        let status = unsafe { route_end_workspace() };
        if status != 0 && std::env::var_os("KICAD_ROUTE_CUDA_TRACE").is_some() {
            // Dropping during unwinding must tolerate a closed stderr.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "route_end_workspace device_status={status}"
            );
        }
    }
}
