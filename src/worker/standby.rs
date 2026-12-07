//! Interpreters started ahead of the next run.
//!
//! A station runs the same procedure over and over, and every run starts
//! its Python workers from scratch: the interpreter, the worker's own
//! imports and its port handshake cost about 50 ms, on the path from
//! "unit identified" to "first phase running". A [`WorkerStandby`] lets a
//! worker start its successor in the background, so the next
//! run adopts an interpreter that is already listening. The successor
//! starts as soon as the current worker is up, while the run's phases
//! execute: back-to-back runs (`--repeat`) leave no time between them.
//!
//! A standby interpreter has run nothing: phase modules are loaded per
//! job, so it holds no procedure code and adopting it is the same as
//! spawning it fresh. It is keyed by everything its spawn depends on
//! (interpreter, procedure directory, worker id, environment), hashed so
//! the environment's secrets are not kept in clear. A run whose key does
//! not match spawns as before, and the stale entry dies with the next
//! [`WorkerStandby::clear`] or with the host.
//!
//! Owned by the station's [`StationPlugHost`](crate::plugs::station_host::StationPlugHost),
//! so only station loops and `--repeat` keep interpreters waiting; a
//! one-shot run never starts one it would not use.

use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::oneshot;

use crate::plugs::process::ChildProcess;

/// An interpreter started for the next run, once its spawn settles.
pub(crate) type Pending = oneshot::Receiver<Result<Ready, String>>;

/// A spawned standby interpreter and the stderr route its reader writes
/// to until a worker adopts it.
pub(crate) struct Ready {
    pub process: ChildProcess,
    pub stderr: std::sync::Arc<super::runner::StderrRoute>,
}

#[derive(Default)]
pub struct WorkerStandby {
    /// By worker id: one waiting interpreter per worker, under the key
    /// of the spawn it was started for.
    entries: Mutex<HashMap<usize, (String, Pending)>>,
}

impl std::fmt::Debug for WorkerStandby {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerStandby")
            .field("held", &self.held_count())
            .finish()
    }
}

impl WorkerStandby {
    pub fn new() -> Self {
        Self::default()
    }

    /// The interpreter waiting for worker `id`, if it was started for
    /// `key`; the caller awaits it. One started for another key (the
    /// procedure, interpreter or environment changed since) is dropped,
    /// which kills it.
    pub(crate) fn take(&self, id: usize, key: &str) -> Option<Pending> {
        let (held, pending) = self.lock().remove(&id)?;
        (held == key).then_some(pending)
    }

    /// Hold `pending` for worker `id` unless one is waiting for the same
    /// key already: one interpreter per worker is all a run can use.
    /// Returns whether it was kept. A refused one is dropped, and so is
    /// one held under an older key, which kills each as soon as its
    /// spawn lands.
    pub(crate) fn offer(&self, id: usize, key: String, pending: Pending) -> bool {
        let mut entries = self.lock();
        if entries.get(&id).is_some_and(|(held, _)| *held == key) {
            return false;
        }
        entries.insert(id, (key, pending));
        true
    }

    pub(crate) fn contains(&self, id: usize, key: &str) -> bool {
        self.lock().get(&id).is_some_and(|(held, _)| held == key)
    }

    /// Drop every waiting interpreter. Dropping a receiver drops the
    /// `ChildProcess` in it, or makes the spawn's send fail and drop it
    /// there, and `Drop for ChildProcess` kills the process either way.
    /// Called when the station swaps its deployment: a new bundle may
    /// come with a new venv.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// `clear`, then wait (bounded) for each spawn still in flight and
    /// kill what it started, before returning. For a deployment swap and
    /// a re-exec: Windows cannot rename a directory a live interpreter
    /// runs from, and `execvp` runs no destructor, so a spawn that lands
    /// after it would be orphaned.
    pub async fn shutdown(&self) {
        let pending: Vec<Pending> = self.lock().drain().map(|(_, (_, p))| p).collect();
        for p in pending {
            if let Ok(Ok(Ok(mut ready))) =
                tokio::time::timeout(std::time::Duration::from_secs(10), p).await
            {
                let _ = ready.process.force_kill().await;
            }
        }
    }

    /// Interpreters held or still spawning (test/diagnostic aid).
    pub fn held_count(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<usize, (String, Pending)>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The identity of a worker spawn, as a SHA-256: two spawns with the same
/// key start the same interpreter with the same arguments and
/// environment.
pub(crate) fn spawn_key(
    python_cmd: &str,
    procedure_dir: &std::path::Path,
    worker_script: &std::path::Path,
    env: &[(String, String)],
) -> String {
    use sha2::{Digest, Sha256};
    let env: std::collections::BTreeMap<&str, &str> =
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let identity = serde_json::json!({
        "python": python_cmd,
        "dir": procedure_dir.to_string_lossy(),
        "script": worker_script.to_string_lossy(),
        "env": env,
    });
    let digest = Sha256::digest(identity.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_key_follows_every_part_of_the_spawn() {
        let env = vec![("WORKER_ID".to_string(), "0".to_string())];
        let base = spawn_key("py", Path::new("/p"), Path::new("/w.py"), &env);
        assert_eq!(
            base,
            spawn_key("py", Path::new("/p"), Path::new("/w.py"), &env)
        );
        assert_ne!(
            base,
            spawn_key("py3", Path::new("/p"), Path::new("/w.py"), &env)
        );
        assert_ne!(
            base,
            spawn_key("py", Path::new("/q"), Path::new("/w.py"), &env)
        );
        assert_ne!(
            base,
            spawn_key("py", Path::new("/p"), Path::new("/x.py"), &env)
        );
        let other_id = vec![("WORKER_ID".to_string(), "1".to_string())];
        assert_ne!(
            base,
            spawn_key("py", Path::new("/p"), Path::new("/w.py"), &other_id)
        );
        // A secret rotated between two runs must not reuse an interpreter
        // started with the old one.
        let mut with_secret = env.clone();
        with_secret.push(("TOKEN".to_string(), "a".to_string()));
        let mut rotated = env.clone();
        rotated.push(("TOKEN".to_string(), "b".to_string()));
        assert_ne!(
            spawn_key("py", Path::new("/p"), Path::new("/w.py"), &with_secret),
            spawn_key("py", Path::new("/p"), Path::new("/w.py"), &rotated)
        );
        assert!(!base.contains("WORKER_ID"));
    }

    #[test]
    fn one_waiting_interpreter_per_worker() {
        let standby = WorkerStandby::new();
        let (_tx1, rx1) = oneshot::channel();
        let (_tx2, rx2) = oneshot::channel();
        assert!(standby.offer(0, "k".into(), rx1));
        assert!(!standby.offer(0, "k".into(), rx2));
        assert!(standby.contains(0, "k"));
        assert!(!standby.contains(1, "k"));
        assert!(standby.take(0, "k").is_some());
        assert!(standby.take(0, "k").is_none());
        let (_tx3, rx3) = oneshot::channel();
        standby.offer(0, "k".into(), rx3);
        standby.clear();
        assert_eq!(standby.held_count(), 0);
    }

    #[test]
    fn a_changed_spawn_replaces_and_never_adopts_the_old_interpreter() {
        let standby = WorkerStandby::new();
        let (old_tx, old) = oneshot::channel::<Result<Ready, String>>();
        standby.offer(0, "old".into(), old);
        // The next run's key differs: nothing to adopt, and the old one
        // is gone (its receiver dropped, so its spawn's send fails and
        // drops the process).
        assert!(standby.take(0, "new").is_none());
        assert!(old_tx.is_closed());
        assert_eq!(standby.held_count(), 0);
        // Offering under a new key replaces the old one the same way.
        let (old_tx, old) = oneshot::channel::<Result<Ready, String>>();
        let (_new_tx, new) = oneshot::channel();
        standby.offer(0, "old".into(), old);
        assert!(standby.offer(0, "new".into(), new));
        assert!(old_tx.is_closed());
        assert_eq!(standby.held_count(), 1);
    }
}
