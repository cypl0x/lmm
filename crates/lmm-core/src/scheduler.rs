//! Job admission and parallel execution.
//!
//! `lmm serve` accepts build jobs from the network, and must do so without
//! letting a busy or hostile peer exhaust the machine. The scheduler is the
//! component that decides *whether* to take a job and *when* to run it.
//!
//! Two limits apply, and they are different in kind:
//!
//! * **Admission** — is this job something we can and want to run at all?
//!   Wrong architecture, missing feature, or over a resource limit means reject
//!   immediately so the client can try another peer, rather than queueing it
//!   behind work we will never get to.
//! * **Concurrency** — how many admitted jobs run at once. Enforced by a
//!   semaphore, so surplus jobs wait rather than oversubscribing the machine.
//!
//! Rejecting early matters more than it looks: a client blocked on a queue it
//! will never reach the front of is worse off than one told "no" in time to ask
//! someone else.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::capabilities::Capabilities;

/// Opaque identifier for an accepted job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct JobId(pub u64);

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "job-{:06}", self.0)
    }
}

/// Operator-configured limits on what this machine will accept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// Maximum builds running at once.
    pub max_jobs: usize,
    /// Cores each job may use. Passed to the builder as `NIX_BUILD_CORES`.
    pub cores_per_job: usize,
    /// Refuse new jobs when free memory is below this.
    pub min_free_memory_bytes: u64,
    /// Refuse new jobs when free store space is below this.
    pub min_free_disk_bytes: u64,
    /// Kill a build that exceeds this. `None` means no limit.
    pub max_build_duration: Option<Duration>,
    /// Refuse jobs whose input closure exceeds this transfer size.
    pub max_closure_bytes: Option<u64>,
}

impl Limits {
    /// Sensible defaults derived from the machine itself.
    ///
    /// The aim is a machine that is useful to the network while still usable by
    /// its owner — this is someone's workstation, not a datacentre node.
    pub fn from_capabilities(caps: &Capabilities) -> Self {
        let cores = caps.cpu.logical_cores;

        // Leave headroom: running one build per core makes the machine
        // unpleasant to use and rarely builds faster, since builds are
        // themselves internally parallel.
        let max_jobs = (cores / 4).clamp(1, 8);
        let cores_per_job = (cores / max_jobs).max(1);

        Self {
            max_jobs,
            cores_per_job,
            // Keep 2 GiB for the operating system and the owner's own work.
            min_free_memory_bytes: 2 << 30,
            // A build that fills the store hurts everything on the machine.
            min_free_disk_bytes: 10 << 30,
            max_build_duration: Some(Duration::from_secs(4 * 60 * 60)),
            max_closure_bytes: Some(20 << 30),
        }
    }

    /// Unlimited — useful for tests and dedicated build machines.
    pub fn unlimited() -> Self {
        Self {
            max_jobs: usize::MAX,
            cores_per_job: 0,
            min_free_memory_bytes: 0,
            min_free_disk_bytes: 0,
            max_build_duration: None,
            max_closure_bytes: None,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::from_capabilities(&Capabilities::detect())
    }
}

/// Why a job was refused.
///
/// Every variant tells the client something actionable: whether to retry here
/// later, or go elsewhere immediately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Rejection {
    #[error("cannot build for {requested}: this machine builds {available:?}")]
    UnsupportedSystem {
        requested: String,
        available: Vec<String>,
    },

    #[error("missing required system features: {missing:?}")]
    MissingFeatures { missing: Vec<String> },

    #[error("at capacity: {running}/{max} jobs running")]
    AtCapacity { running: usize, max: usize },

    #[error("insufficient memory: {available} bytes free, need {required}")]
    InsufficientMemory { available: u64, required: u64 },

    #[error("insufficient disk: {available} bytes free, need {required}")]
    InsufficientDisk { available: u64, required: u64 },

    #[error("closure too large: {size} bytes exceeds limit of {limit}")]
    ClosureTooLarge { size: u64, limit: u64 },

    #[error("not accepting jobs")]
    Paused,
}

impl Rejection {
    /// Whether retrying against *this* peer could later succeed.
    ///
    /// Capacity and resource pressure pass; an architecture mismatch never
    /// will, so a client should not waste a retry on it.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Rejection::AtCapacity { .. }
                | Rejection::InsufficientMemory { .. }
                | Rejection::InsufficientDisk { .. }
                | Rejection::Paused
        )
    }
}

/// A job's position in its lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobState {
    /// Admitted, waiting for a concurrency slot.
    Queued,
    /// Input closure is being transferred from the client.
    Transferring {
        received_bytes: u64,
        total_bytes: u64,
    },
    Building {
        started: SystemTime,
    },
    /// Built; outputs are going back to the client.
    Returning,
    Completed {
        started: SystemTime,
        finished: SystemTime,
    },
    Failed {
        message: String,
    },
}

impl JobState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, JobState::Completed { .. } | JobState::Failed { .. })
    }

    /// Short label for UIs.
    pub fn label(&self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Transferring { .. } => "transferring",
            JobState::Building { .. } => "building",
            JobState::Returning => "returning",
            JobState::Completed { .. } => "completed",
            JobState::Failed { .. } => "failed",
        }
    }
}

/// A job being tracked by the scheduler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    /// The derivation being built.
    pub drv_path: String,
    /// Short identifier of the peer that submitted it.
    pub peer: String,
    pub system: String,
    pub state: JobState,
    pub submitted: SystemTime,
}

/// Live resource readings, sampled when a job asks for admission.
///
/// Passed in rather than probed internally so that admission is testable
/// without a machine in a particular state.
#[derive(Debug, Clone, Copy)]
pub struct ResourceSnapshot {
    pub available_memory_bytes: u64,
    pub free_disk_bytes: u64,
}

impl ResourceSnapshot {
    /// Sample the current machine.
    pub fn sample(caps: &Capabilities) -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        Self {
            available_memory_bytes: sys.available_memory(),
            free_disk_bytes: caps.store.free_bytes.unwrap_or(u64::MAX),
        }
    }
}

/// A granted concurrency slot.
///
/// Holding this is what permits a build to run; dropping it releases the slot
/// back to the semaphore. Tying the slot to a guard means a panicking or
/// cancelled build cannot leak capacity.
#[derive(Debug)]
pub struct JobSlot {
    pub id: JobId,
    _permit: OwnedSemaphorePermit,
}

/// Admits and tracks build jobs.
#[derive(Clone, Debug)]
pub struct Scheduler {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    caps: Capabilities,
    limits: Mutex<Limits>,
    /// Bounds concurrent builds. Sized to `limits.max_jobs` at construction.
    slots: Arc<Semaphore>,
    /// The semaphore's full permit count, which it does not expose itself.
    total_permits: usize,
    jobs: Mutex<HashMap<JobId, Job>>,
    next_id: AtomicU64,
    paused: std::sync::atomic::AtomicBool,
    /// Cumulative counters, for `lmm status`.
    completed: AtomicU64,
    failed: AtomicU64,
}

impl Scheduler {
    pub fn new(caps: Capabilities, limits: Limits) -> Self {
        // Semaphore permits are `usize` but must be finite; `unlimited()` uses
        // usize::MAX, which the semaphore cannot represent.
        let permits = limits.max_jobs.min(Semaphore::MAX_PERMITS);
        Self {
            inner: Arc::new(Inner {
                caps,
                slots: Arc::new(Semaphore::new(permits)),
                total_permits: permits,
                limits: Mutex::new(limits),
                jobs: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                paused: std::sync::atomic::AtomicBool::new(false),
                completed: AtomicU64::new(0),
                failed: AtomicU64::new(0),
            }),
        }
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.inner.caps
    }

    pub async fn limits(&self) -> Limits {
        self.inner.limits.lock().await.clone()
    }

    /// Stop accepting new jobs. Running jobs continue to completion.
    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    /// Jobs currently occupying a concurrency slot.
    pub fn running(&self) -> usize {
        self.inner
            .total_permits
            .saturating_sub(self.inner.slots.available_permits())
    }

    /// Total concurrency slots this machine offers.
    pub fn capacity(&self) -> usize {
        self.inner.total_permits
    }

    /// Decide whether a job may be admitted.
    ///
    /// This performs no state change, so it is also the honest answer to a
    /// peer's "would you take this?" query.
    pub async fn check_admission(
        &self,
        drv: &lmm_nix::Derivation,
        closure_bytes: Option<u64>,
        resources: ResourceSnapshot,
    ) -> Result<(), Rejection> {
        if self.is_paused() {
            return Err(Rejection::Paused);
        }

        let caps = &self.inner.caps;
        if !caps.supports_system(&drv.platform) {
            let mut available = vec![caps.system.clone()];
            available.extend(caps.extra_platforms.iter().cloned());
            return Err(Rejection::UnsupportedSystem {
                requested: drv.platform.clone(),
                available,
            });
        }

        let required = drv.required_system_features();
        let mut missing: Vec<_> = required
            .iter()
            .filter(|f| !caps.features.contains(*f))
            .cloned()
            .collect();
        // Sorted so the message is stable regardless of the order the
        // derivation happened to list its features in.
        missing.sort();
        if !missing.is_empty() {
            return Err(Rejection::MissingFeatures { missing });
        }

        let limits = self.inner.limits.lock().await;

        if let (Some(size), Some(limit)) = (closure_bytes, limits.max_closure_bytes) {
            if size > limit {
                return Err(Rejection::ClosureTooLarge { size, limit });
            }
        }

        if resources.available_memory_bytes < limits.min_free_memory_bytes {
            return Err(Rejection::InsufficientMemory {
                available: resources.available_memory_bytes,
                required: limits.min_free_memory_bytes,
            });
        }

        if resources.free_disk_bytes < limits.min_free_disk_bytes {
            return Err(Rejection::InsufficientDisk {
                available: resources.free_disk_bytes,
                required: limits.min_free_disk_bytes,
            });
        }

        Ok(())
    }

    /// Admit a job, registering it as queued.
    ///
    /// Admission does not grant a concurrency slot — call [`Self::acquire_slot`]
    /// for that. The split lets a peer be told "accepted, you are third in
    /// line" instead of being held on an open connection with no explanation.
    pub async fn admit(
        &self,
        drv: &lmm_nix::Derivation,
        drv_path: String,
        peer: String,
        closure_bytes: Option<u64>,
        resources: ResourceSnapshot,
    ) -> Result<JobId, Rejection> {
        self.check_admission(drv, closure_bytes, resources).await?;

        let id = JobId(self.inner.next_id.fetch_add(1, Ordering::SeqCst));
        let job = Job {
            id,
            drv_path,
            peer,
            system: drv.platform.clone(),
            state: JobState::Queued,
            submitted: SystemTime::now(),
        };
        self.inner.jobs.lock().await.insert(id, job);
        Ok(id)
    }

    /// Wait for a concurrency slot.
    ///
    /// The returned guard must be held for the duration of the build; dropping
    /// it frees the slot.
    pub async fn acquire_slot(&self, id: JobId) -> JobSlot {
        let permit = self
            .inner
            .slots
            .clone()
            .acquire_owned()
            .await
            // The semaphore is owned by `Inner` and never closed, so this
            // cannot fail while a `Scheduler` handle exists.
            .expect("scheduler semaphore is never closed");
        JobSlot {
            id,
            _permit: permit,
        }
    }

    /// Try to take a slot without waiting.
    pub fn try_acquire_slot(&self, id: JobId) -> Option<JobSlot> {
        self.inner
            .slots
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| JobSlot {
                id,
                _permit: permit,
            })
    }

    pub async fn set_state(&self, id: JobId, state: JobState) {
        let mut jobs = self.inner.jobs.lock().await;
        if let Some(job) = jobs.get_mut(&id) {
            match &state {
                JobState::Completed { .. } => {
                    self.inner.completed.fetch_add(1, Ordering::Relaxed);
                }
                JobState::Failed { .. } => {
                    self.inner.failed.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            job.state = state;
        }
    }

    pub async fn job(&self, id: JobId) -> Option<Job> {
        self.inner.jobs.lock().await.get(&id).cloned()
    }

    /// All tracked jobs, newest first.
    pub async fn jobs(&self) -> Vec<Job> {
        let mut jobs: Vec<_> = self.inner.jobs.lock().await.values().cloned().collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.id));
        jobs
    }

    pub async fn active_jobs(&self) -> Vec<Job> {
        self.jobs()
            .await
            .into_iter()
            .filter(|j| !j.state.is_terminal())
            .collect()
    }

    /// Drop finished jobs older than `keep`, so a long-running server does not
    /// grow its history without bound.
    pub async fn prune(&self, keep: Duration) -> usize {
        let now = SystemTime::now();
        let mut jobs = self.inner.jobs.lock().await;
        let before = jobs.len();
        jobs.retain(|_, job| {
            if !job.state.is_terminal() {
                return true;
            }
            now.duration_since(job.submitted)
                .map(|age| age < keep)
                .unwrap_or(true)
        });
        before - jobs.len()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            completed: self.inner.completed.load(Ordering::Relaxed),
            failed: self.inner.failed.load(Ordering::Relaxed),
            available_slots: self.inner.slots.available_permits(),
            paused: self.is_paused(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub completed: u64,
    pub failed: u64,
    pub available_slots: usize,
    pub paused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::{CpuInfo, MemoryInfo, StoreInfo};

    fn test_caps() -> Capabilities {
        Capabilities {
            system: "x86_64-linux".into(),
            extra_platforms: vec!["i686-linux".into()],
            features: ["big-parallel", "kvm"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            cpu: CpuInfo {
                logical_cores: 16,
                physical_cores: Some(8),
                model: "Test".into(),
                arch: "x86_64".into(),
                frequency_mhz: None,
            },
            memory: MemoryInfo {
                total_bytes: 32 << 30,
                available_bytes: 16 << 30,
            },
            gpus: vec![],
            store: StoreInfo {
                store_dir: "/nix/store".into(),
                free_bytes: Some(500 << 30),
            },
            nix_version: Some("2.34.8".into()),
        }
    }

    fn healthy() -> ResourceSnapshot {
        ResourceSnapshot {
            available_memory_bytes: 16 << 30,
            free_disk_bytes: 500 << 30,
        }
    }

    fn drv(platform: &str, features: &str) -> lmm_nix::Derivation {
        let env = if features.is_empty() {
            String::new()
        } else {
            format!(r#"("requiredSystemFeatures","{features}")"#)
        };
        lmm_nix::Derivation::parse(&format!(
            r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"{platform}","/bin/sh",[],[{env}])"#
        ))
        .unwrap()
    }

    #[test]
    fn default_limits_leave_the_machine_usable() {
        let limits = Limits::from_capabilities(&test_caps());
        // 16 cores should not mean 16 concurrent builds.
        assert_eq!(limits.max_jobs, 4);
        assert_eq!(limits.cores_per_job, 4);
        assert!(limits.min_free_memory_bytes > 0);

        // A tiny machine still gets one usable slot rather than zero.
        let mut small = test_caps();
        small.cpu.logical_cores = 2;
        let small_limits = Limits::from_capabilities(&small);
        assert_eq!(small_limits.max_jobs, 1);
        assert!(small_limits.cores_per_job >= 1);
    }

    #[tokio::test]
    async fn admits_a_job_it_can_build() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));
        let id = s
            .admit(
                &drv("x86_64-linux", "big-parallel"),
                "/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x.drv".into(),
                "peer1".into(),
                Some(1 << 30),
                healthy(),
            )
            .await
            .unwrap();

        let job = s.job(id).await.unwrap();
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.peer, "peer1");
    }

    #[tokio::test]
    async fn rejects_wrong_architecture_as_non_retryable() {
        let s = Scheduler::new(test_caps(), Limits::default());
        let err = s
            .check_admission(&drv("aarch64-darwin", ""), None, healthy())
            .await
            .unwrap_err();

        assert!(matches!(err, Rejection::UnsupportedSystem { .. }));
        // Retrying here will never help — the client must go elsewhere.
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn rejects_missing_features_and_names_them() {
        let s = Scheduler::new(test_caps(), Limits::default());
        let err = s
            .check_admission(&drv("x86_64-linux", "cuda benchmark"), None, healthy())
            .await
            .unwrap_err();

        match err {
            Rejection::MissingFeatures { missing } => {
                assert_eq!(missing, vec!["benchmark", "cuda"]);
            }
            other => panic!("expected MissingFeatures, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_when_resources_are_short_but_marks_it_retryable() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));

        let starved = ResourceSnapshot {
            available_memory_bytes: 100 << 20,
            free_disk_bytes: 500 << 30,
        };
        let err = s
            .check_admission(&drv("x86_64-linux", ""), None, starved)
            .await
            .unwrap_err();
        assert!(matches!(err, Rejection::InsufficientMemory { .. }));
        // Memory frees up; this is worth retrying here.
        assert!(err.is_retryable());

        let full = ResourceSnapshot {
            available_memory_bytes: 16 << 30,
            free_disk_bytes: 1 << 30,
        };
        let err = s
            .check_admission(&drv("x86_64-linux", ""), None, full)
            .await
            .unwrap_err();
        assert!(matches!(err, Rejection::InsufficientDisk { .. }));
    }

    #[tokio::test]
    async fn rejects_an_oversized_closure() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));
        let err = s
            .check_admission(&drv("x86_64-linux", ""), Some(100 << 30), healthy())
            .await
            .unwrap_err();
        assert!(matches!(err, Rejection::ClosureTooLarge { .. }));
    }

    #[tokio::test]
    async fn pausing_stops_admission_without_killing_running_work() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));

        let id = s
            .admit(
                &drv("x86_64-linux", ""),
                "d".into(),
                "p".into(),
                None,
                healthy(),
            )
            .await
            .unwrap();
        let slot = s.acquire_slot(id).await;

        s.pause();
        let err = s
            .check_admission(&drv("x86_64-linux", ""), None, healthy())
            .await
            .unwrap_err();
        assert_eq!(err, Rejection::Paused);
        assert!(err.is_retryable());

        // The already-running job kept its slot.
        assert_eq!(slot.id, id);

        s.resume();
        assert!(
            s.check_admission(&drv("x86_64-linux", ""), None, healthy())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn concurrency_is_bounded_by_max_jobs() {
        let limits = Limits {
            max_jobs: 2,
            ..Limits::from_capabilities(&test_caps())
        };
        let s = Scheduler::new(test_caps(), limits);

        let a = s.try_acquire_slot(JobId(1)).expect("first slot");
        let b = s.try_acquire_slot(JobId(2)).expect("second slot");
        // Third must wait: the machine only offered two.
        assert!(s.try_acquire_slot(JobId(3)).is_none());

        drop(a);
        let c = s.try_acquire_slot(JobId(3)).expect("slot freed by drop");

        drop(b);
        drop(c);
        assert_eq!(s.stats().available_slots, 2);
    }

    #[tokio::test]
    async fn a_dropped_slot_releases_capacity_even_on_panic() {
        let limits = Limits {
            max_jobs: 1,
            ..Limits::from_capabilities(&test_caps())
        };
        let s = Scheduler::new(test_caps(), limits);

        // Simulate a build task that panics while holding a slot.
        let s2 = s.clone();
        let handle = tokio::spawn(async move {
            let _slot = s2.acquire_slot(JobId(1)).await;
            panic!("build exploded");
        });
        assert!(handle.await.is_err());

        // Capacity must have come back; otherwise one crash would permanently
        // shrink the machine.
        assert!(s.try_acquire_slot(JobId(2)).is_some());
    }

    #[tokio::test]
    async fn tracks_state_transitions_and_counts_outcomes() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));
        let id = s
            .admit(
                &drv("x86_64-linux", ""),
                "d".into(),
                "p".into(),
                None,
                healthy(),
            )
            .await
            .unwrap();

        let started = SystemTime::now();
        s.set_state(id, JobState::Building { started }).await;
        assert_eq!(s.job(id).await.unwrap().state.label(), "building");
        assert_eq!(s.active_jobs().await.len(), 1);

        s.set_state(
            id,
            JobState::Completed {
                started,
                finished: SystemTime::now(),
            },
        )
        .await;

        assert!(s.job(id).await.unwrap().state.is_terminal());
        assert!(s.active_jobs().await.is_empty());
        assert_eq!(s.stats().completed, 1);
        assert_eq!(s.stats().failed, 0);
    }

    #[tokio::test]
    async fn prune_drops_finished_history_but_keeps_live_jobs() {
        let s = Scheduler::new(test_caps(), Limits::from_capabilities(&test_caps()));

        let done = s
            .admit(
                &drv("x86_64-linux", ""),
                "a".into(),
                "p".into(),
                None,
                healthy(),
            )
            .await
            .unwrap();
        let live = s
            .admit(
                &drv("x86_64-linux", ""),
                "b".into(),
                "p".into(),
                None,
                healthy(),
            )
            .await
            .unwrap();

        s.set_state(
            done,
            JobState::Failed {
                message: "boom".into(),
            },
        )
        .await;

        // Zero retention: every terminal job is eligible.
        let removed = s.prune(Duration::ZERO).await;
        assert_eq!(removed, 1);
        assert!(s.job(done).await.is_none());
        assert!(s.job(live).await.is_some());
    }

    #[test]
    fn unlimited_limits_do_not_overflow_the_semaphore() {
        // `usize::MAX` permits would panic inside tokio's Semaphore.
        let s = Scheduler::new(test_caps(), Limits::unlimited());
        assert!(s.try_acquire_slot(JobId(1)).is_some());
    }

    #[test]
    fn job_ids_render_readably() {
        assert_eq!(JobId(42).to_string(), "job-000042");
    }
}
