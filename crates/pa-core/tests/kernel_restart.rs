// Pedantic-gate dispositions as src/lib.rs (large_futures/too_many_lines/casts).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
// The whole target spawns real interpreter processes, so it stays off the
// windows cross-check (the same gate the sibling kernel targets carry).
#![cfg(unix)]

//! Verifier integration tests for the kernel restart lifecycle: Reset and
//! Restore in either order, the snapshot barrier a restart runs before the
//! teardown, and the staged-temp hygiene a restart leaves behind. The kernel
//! Python is ambient product state; skipped when absent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use pa_core::kernel::provisioner::{IpythonKernelProvisioner, IpythonKernelProvisionerOptions};
use pa_core::kernel::shared::{ExecuteOptions, ExecuteStatus, KernelShutdownOptions};
use pa_core::kernel::state_snapshot::{snapshot_available_in, snapshot_path_in};

/// The kernel Python with prime-agent-runtime installed (see
/// `kernel_snapshot_resume.rs`); skipped with a note when absent.
fn kernel_python() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PA_CORE_KERNEL_PYTHON") {
        let explicit = PathBuf::from(explicit);
        assert!(
            explicit.exists(),
            "PA_CORE_KERNEL_PYTHON {} not found",
            explicit.display()
        );
        return Some(explicit);
    }
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live restart test",
        candidate.display()
    );
    None
}

/// A provisioner whose snapshots live in `<dir>/artifacts`.
fn provisioner(dir: &Path, python: PathBuf) -> IpythonKernelProvisioner {
    let artifacts = dir.join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    IpythonKernelProvisioner::new(
        dir,
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts),
            ..Default::default()
        },
    )
}

fn artifacts_dir(dir: &Path) -> PathBuf {
    dir.join("artifacts")
}

/// Run one cell that must settle ok.
async fn run_cell(manager: &pa_core::kernel::manager::ReplKernelManager, code: &str) {
    let result = manager
        .execute(code, ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        result.status,
        ExecuteStatus::Ok,
        "cell failed: {}",
        result.stderr
    );
}

/// The cell's last-expression value, asserted ok.
async fn value(
    manager: &pa_core::kernel::manager::ReplKernelManager,
    code: &str,
) -> Option<String> {
    let result = manager
        .execute(code, ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        result.status,
        ExecuteStatus::Ok,
        "cell failed: {}",
        result.stderr
    );
    result.result
}

/// Reset after a flushed namespace: the restore choice made afterwards clears
/// the reset, but the discarded namespace is gone, so the next boot is empty
/// and the restart reports no snapshot.
#[tokio::test]
async fn reset_then_restore_before_the_next_boot_starts_empty() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let provisioner = provisioner(dir.path(), python);
    let first = provisioner.ensure(None, None).await.unwrap();
    run_cell(&first, "marker = 431").await;
    // A flushing stop leaves a complete payload, like any settled session end.
    provisioner
        .stop_kernel(Some(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        }))
        .await;
    assert!(snapshot_available_in(artifacts_dir(dir.path())));

    let reset = provisioner.restart_kernel(false).await;
    assert_eq!(reset.discard_error, None);
    assert!(!reset.snapshot_available, "the reset deleted the namespace");

    let restore = provisioner.restart_kernel(true).await;
    assert!(
        !restore.snapshot_available,
        "no complete snapshot is left to restore"
    );

    let revived = provisioner.ensure(None, None).await.unwrap();
    assert_eq!(
        value(&revived, "'marker' in globals()").await.as_deref(),
        Some("False"),
        "the next boot starts empty"
    );
}

/// A restart that keeps the snapshot commits a complete payload before the
/// kill, even while another capture is in flight: the next boot revives the
/// namespace instead of starting empty.
#[tokio::test]
async fn a_restart_during_a_capture_restores_a_complete_snapshot() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let provisioner = provisioner(dir.path(), python);
    let first = provisioner.ensure(None, None).await.unwrap();
    run_cell(&first, "marker = 432").await;

    let capture = tokio::spawn({
        let manager = first.clone();
        async move { manager.snapshot_state().await }
    });
    let restart = provisioner.restart_kernel(true).await;
    let _ = tokio::time::timeout(Duration::from_secs(20), capture).await;
    assert_eq!(restart.discard_error, None);
    assert!(
        restart.snapshot_available,
        "the restart reports the complete snapshot it kept"
    );

    let revived = provisioner.ensure(None, None).await.unwrap();
    assert_eq!(value(&revived, "marker").await.as_deref(), Some("432"));
}

/// Staged snapshot temps are a killed writer's leftovers: a boot and a reset
/// both sweep them, and the payload keeps its own name.
#[tokio::test]
async fn restarts_and_boots_leave_no_staged_snapshot_temps() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let provisioner = provisioner(dir.path(), python);
    let artifacts = artifacts_dir(dir.path());
    std::fs::write(artifacts.join("kernel-state.dill.deadbeef.tmp"), b"x").unwrap();
    std::fs::write(artifacts.join("kernel-state.json.deadbeef.tmp"), b"x").unwrap();

    let first = provisioner.ensure(None, None).await.unwrap();
    assert!(!artifacts.join("kernel-state.dill.deadbeef.tmp").exists());
    assert!(!artifacts.join("kernel-state.json.deadbeef.tmp").exists());
    run_cell(&first, "marker = 433").await;

    std::fs::write(artifacts.join("kernel-state.dill.cafebabe.tmp"), b"x").unwrap();
    provisioner.restart_kernel(false).await;
    assert!(!artifacts.join("kernel-state.dill.cafebabe.tmp").exists());
    assert!(!snapshot_path_in(&artifacts).exists());
}
