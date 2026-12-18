//! Parallel job cap for worker pools and polint-spawned child processes.
//!
//! Unset, polint uses 80% of [`std::thread::available_parallelism`]. `--jobs`
//! and `POLINT_JOBS` accept a core count, a percentage such as `80%`, or `0`
//! (or `0%`) to use every available CPU. The resolved count is not a cache
//! input: it must not change diagnostics.

use anyhow::{Context, Result, bail};
#[cfg(feature = "engine")]
use std::process::Command;
use std::str::FromStr;
use std::sync::OnceLock;
#[cfg(any(not(feature = "engine"), test))]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Environment override, same grammar as `--jobs`.
pub(crate) const JOBS_ENV: &str = "POLINT_JOBS";

/// Default fraction of available CPUs when neither `--jobs` nor `POLINT_JOBS` is set.
pub(crate) const DEFAULT_PERCENT: u32 = 80;

/// Stack each analysis worker thread gets.
///
/// Parsers and syntax-tree walks recurse once per nesting level, and the
/// parser stops a file at a fixed nesting limit. This stack holds a parse and
/// walk at that limit in an unoptimised build, with room to spare; the
/// operating system commits only the pages a thread touches.
pub(crate) const WORKER_STACK_BYTES: usize = 64 * 1024 * 1024;

static RESOLVED: OnceLock<usize> = OnceLock::new();

/// How the user asked to size the worker pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobsSpec {
    /// 80% of available CPUs.
    Auto,
    /// Every available CPU (`0`, `0%`, or `100%`).
    All,
    /// An explicit core count, later capped at available CPUs.
    Count(usize),
    /// A percentage of available CPUs in `1..=99`.
    Percent(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JobsError {
    Invalid { value: String },
    InvalidPercent { value: String },
}

impl std::fmt::Display for JobsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { value } => write!(
                f,
                "invalid --jobs value `{value}`: use a core count, a percentage such as `80%`, or `0` to use every available CPU"
            ),
            Self::InvalidPercent { value } => {
                write!(
                    f,
                    "invalid --jobs percentage `{value}`: use an integer from 0 to 100"
                )
            }
        }
    }
}

impl std::error::Error for JobsError {}

impl FromStr for JobsSpec {
    type Err = JobsError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        parse_jobs_spec(raw)
    }
}

pub(crate) fn parse_jobs_spec(raw: &str) -> Result<JobsSpec, JobsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(JobsError::Invalid {
            value: raw.to_string(),
        });
    }
    if let Some(percent) = trimmed.strip_suffix('%') {
        let percent = percent.trim();
        let value = percent
            .parse::<u32>()
            .map_err(|_| JobsError::InvalidPercent {
                value: raw.to_string(),
            })?;
        return match value {
            0 | 100 => Ok(JobsSpec::All),
            1..=99 => Ok(JobsSpec::Percent(value)),
            _ => Err(JobsError::InvalidPercent {
                value: raw.to_string(),
            }),
        };
    }
    let value = trimmed.parse::<usize>().map_err(|_| JobsError::Invalid {
        value: raw.to_string(),
    })?;
    if value == 0 {
        Ok(JobsSpec::All)
    } else {
        Ok(JobsSpec::Count(value))
    }
}

/// Reads `POLINT_JOBS` when `--jobs` was omitted.
pub(crate) fn spec_from_env() -> Result<JobsSpec> {
    match std::env::var(JOBS_ENV) {
        Ok(raw) if !raw.trim().is_empty() => {
            parse_jobs_spec(&raw).with_context(|| format!("invalid {JOBS_ENV} value `{raw}`"))
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(JobsSpec::Auto),
        Err(error) => bail!("invalid {JOBS_ENV}: {error}"),
    }
}

pub(crate) fn available_cpus() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

pub(crate) fn resolve_job_count(spec: JobsSpec, available: usize) -> usize {
    let available = available.max(1);
    match spec {
        JobsSpec::Auto => percent_of(available, DEFAULT_PERCENT),
        JobsSpec::All => available,
        JobsSpec::Count(count) => count.max(1).min(available),
        JobsSpec::Percent(percent) => percent_of(available, percent),
    }
}

fn percent_of(available: usize, percent: u32) -> usize {
    available
        .saturating_mul(percent as usize)
        .saturating_div(100)
        .max(1)
        .min(available)
}

/// Resolves `--jobs` / `POLINT_JOBS` / the 80% default and records the worker
/// budget (installing the Rayon pool when the engine feature is enabled).
pub(crate) fn install_from_cli_flag(cli_jobs: Option<&str>) -> Result<usize> {
    let spec = match cli_jobs {
        Some(raw) => {
            parse_jobs_spec(raw).with_context(|| format!("invalid --jobs value `{raw}`"))?
        }
        None => spec_from_env()?,
    };
    Ok(install(spec))
}

pub(crate) fn install(spec: JobsSpec) -> usize {
    let count = resolve_job_count(spec, available_cpus());
    let count = *RESOLVED.get_or_init(|| count);
    #[cfg(feature = "engine")]
    if let Err(error) = rayon::ThreadPoolBuilder::new()
        .num_threads(count)
        .stack_size(WORKER_STACK_BYTES)
        .build_global()
    {
        tracing::debug!(
            error = %error,
            jobs = count,
            "rayon global pool already initialized"
        );
    }
    count
}

/// Runs `work` on a thread with [`WORKER_STACK_BYTES`] of stack and returns its
/// result. Analysis stages that do not run on the worker pool run on the
/// thread that started them, so a command runs here rather than on the main
/// thread, whose stack the operating system sizes. A panic in `work` resumes
/// on the calling thread.
pub(crate) fn on_worker_stack<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let handle = std::thread::Builder::new()
        .name("polint-main".to_string())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(work)
        .context("start the command thread")?;
    match handle.join() {
        Ok(value) => Ok(value),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

pub(crate) fn resolved_job_count() -> usize {
    *RESOLVED.get_or_init(|| resolve_job_count(JobsSpec::Auto, available_cpus()))
}

/// Runs `item_count` indexed work items across at most `max_workers` threads
/// (including the calling thread), using [`WORKER_STACK_BYTES`] stacks for
/// spawned workers, and returns results in `0..item_count` order.
#[cfg(any(not(feature = "engine"), test))]
pub(crate) fn run_bounded_indexed<R, F>(item_count: usize, max_workers: usize, work: F) -> Vec<R>
where
    R: Send + Sync,
    F: Fn(usize) -> R + Sync,
{
    run_bounded_with_spawner(item_count, max_workers, None, &work, spawn_worker_thread)
}

/// Runs indexed work items in the dispatch sequence given by `order` (a
/// permutation of `0..order.len()`) across at most `max_workers` threads
/// (including the calling thread), using [`WORKER_STACK_BYTES`] stacks for
/// spawned workers, and returns results in `0..order.len()` slot order.
#[cfg(any(not(feature = "engine"), test))]
pub(crate) fn run_bounded_in_order<R, F>(order: &[usize], max_workers: usize, work: F) -> Vec<R>
where
    R: Send + Sync,
    F: Fn(usize) -> R + Sync,
{
    run_bounded_with_spawner(
        order.len(),
        max_workers,
        Some(order),
        &work,
        spawn_worker_thread,
    )
}

#[cfg(any(not(feature = "engine"), test))]
fn spawn_worker_thread<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    worker_id: usize,
    body: Box<dyn FnOnce() + Send + 'env>,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, ()>> {
    std::thread::Builder::new()
        .name(format!("polint-worker-{worker_id}"))
        .stack_size(WORKER_STACK_BYTES)
        .spawn_scoped(scope, body)
}

/// Bounded scoped scheduler shared by thin-SDK execution paths.
///
/// Serial work (`workers <= 1`) executes directly on the calling thread's
/// command stack without spawning. Parallel work spawns at most `workers - 1`
/// helper threads (each with [`WORKER_STACK_BYTES`]) and lets the calling
/// thread participate as worker 0. If spawning a helper fails, remaining
/// unclaimed items are drained by the calling thread and any already-spawned
/// helpers so work is never dropped or duplicated.
#[cfg(any(not(feature = "engine"), test))]
fn run_bounded_with_spawner<R, F, S>(
    item_count: usize,
    max_workers: usize,
    order: Option<&[usize]>,
    work: &F,
    mut spawn_worker: S,
) -> Vec<R>
where
    R: Send + Sync,
    F: Fn(usize) -> R + Sync,
    S: for<'scope, 'env> FnMut(
        &'scope std::thread::Scope<'scope, 'env>,
        usize,
        Box<dyn FnOnce() + Send + 'env>,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, ()>>,
{
    if item_count == 0 {
        return Vec::new();
    }
    debug_assert!(order.is_none_or(|ord| ord.len() == item_count));

    let workers = max_workers.max(1).min(item_count);
    if workers <= 1 {
        return match order {
            None => (0..item_count).map(work).collect(),
            Some(ord) => {
                let mut slots: Vec<Option<R>> = (0..item_count).map(|_| None).collect();
                for &index in ord {
                    slots[index] = Some(work(index));
                }
                slots.into_iter().flatten().collect()
            }
        };
    }

    let next = AtomicUsize::new(0);
    let slots: Vec<OnceLock<R>> = (0..item_count).map(|_| OnceLock::new()).collect();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers - 1);
        for worker_id in 1..workers {
            let next = &next;
            let slots = &slots;
            let body: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
                while let Some(step) = claim_next(next, item_count) {
                    let index = match order {
                        Some(ord) => ord[step],
                        None => step,
                    };
                    let _ = slots[index].set(work(index));
                }
            });
            match spawn_worker(scope, worker_id, body) {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }

        while let Some(step) = claim_next(&next, item_count) {
            let index = match order {
                Some(ord) => ord[step],
                None => step,
            };
            let _ = slots[index].set(work(index));
        }

        let mut first_panic = None;
        for handle in handles {
            if let Err(payload) = handle.join()
                && first_panic.is_none()
            {
                first_panic = Some(payload);
            }
        }
        if let Some(payload) = first_panic {
            std::panic::resume_unwind(payload);
        }
    });

    slots.into_iter().filter_map(OnceLock::into_inner).collect()
}

#[cfg(any(not(feature = "engine"), test))]
#[inline]
fn claim_next(next: &AtomicUsize, limit: usize) -> Option<usize> {
    let step = next.fetch_add(1, Ordering::Relaxed);
    (step < limit).then_some(step)
}

/// Caps Cargo, Go, Rayon, and nested polint processes at the resolved job count.
#[cfg(feature = "engine")]
pub(crate) fn apply_to_command(command: &mut Command) {
    let jobs = resolved_job_count().to_string();
    command
        .env(JOBS_ENV, &jobs)
        .env("CARGO_BUILD_JOBS", &jobs)
        .env("GOMAXPROCS", &jobs)
        .env("RAYON_NUM_THREADS", &jobs);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_jobs_spec_should_treat_zero_as_all_cpus() {
        assert_eq!(parse_jobs_spec("0").unwrap(), JobsSpec::All);
        assert_eq!(parse_jobs_spec("0%").unwrap(), JobsSpec::All);
        assert_eq!(parse_jobs_spec("100%").unwrap(), JobsSpec::All);
    }

    #[test]
    fn parse_jobs_spec_should_accept_core_counts() {
        assert_eq!(parse_jobs_spec("1").unwrap(), JobsSpec::Count(1));
        assert_eq!(parse_jobs_spec(" 8 ").unwrap(), JobsSpec::Count(8));
    }

    #[test]
    fn parse_jobs_spec_should_accept_percentages() {
        assert_eq!(parse_jobs_spec("80%").unwrap(), JobsSpec::Percent(80));
        assert_eq!(parse_jobs_spec("50 %").unwrap(), JobsSpec::Percent(50));
    }

    #[test]
    fn parse_jobs_spec_should_reject_empty_and_non_numeric_values() {
        assert!(matches!(
            parse_jobs_spec(""),
            Err(JobsError::Invalid { .. })
        ));
        assert!(matches!(
            parse_jobs_spec("max"),
            Err(JobsError::Invalid { .. })
        ));
        assert!(matches!(
            parse_jobs_spec("-1"),
            Err(JobsError::Invalid { .. })
        ));
    }

    #[test]
    fn parse_jobs_spec_should_reject_percentages_above_100() {
        assert!(matches!(
            parse_jobs_spec("101%"),
            Err(JobsError::InvalidPercent { .. })
        ));
        assert!(matches!(
            parse_jobs_spec("12.5%"),
            Err(JobsError::InvalidPercent { .. })
        ));
    }

    #[test]
    fn resolve_job_count_should_use_eighty_percent_by_default() {
        assert_eq!(resolve_job_count(JobsSpec::Auto, 10), 8);
        assert_eq!(resolve_job_count(JobsSpec::Auto, 8), 6);
        assert_eq!(resolve_job_count(JobsSpec::Auto, 1), 1);
        assert_eq!(resolve_job_count(JobsSpec::Auto, 2), 1);
    }

    #[test]
    fn resolve_job_count_should_use_every_cpu_for_all() {
        assert_eq!(resolve_job_count(JobsSpec::All, 8), 8);
        assert_eq!(resolve_job_count(JobsSpec::All, 1), 1);
    }

    #[test]
    fn resolve_job_count_should_cap_requested_cores_at_available() {
        assert_eq!(resolve_job_count(JobsSpec::Count(3), 8), 3);
        assert_eq!(resolve_job_count(JobsSpec::Count(99), 4), 4);
    }

    #[test]
    fn resolve_job_count_should_keep_at_least_one_worker() {
        assert_eq!(resolve_job_count(JobsSpec::Percent(1), 1), 1);
        assert_eq!(resolve_job_count(JobsSpec::Auto, 0), 1);
    }

    #[test]
    fn run_bounded_handles_empty_and_tiny_lists_across_job_budgets() {
        let auto_jobs = resolve_job_count(JobsSpec::Auto, available_cpus());
        for budget in [1, 2, auto_jobs] {
            assert!(run_bounded_indexed(0, budget, |index| index).is_empty());
            assert!(run_bounded_in_order(&[], budget, |index| index).is_empty());
            for len in [1usize, 2, 3] {
                let expected: Vec<usize> = (0..len).map(|i| i * 10 + 1).collect();
                assert_eq!(run_bounded_indexed(len, budget, |i| i * 10 + 1), expected);
                let reversed: Vec<usize> = (0..len).rev().collect();
                assert_eq!(
                    run_bounded_in_order(&reversed, budget, |i| i * 10 + 1),
                    expected
                );
            }
        }
    }

    #[test]
    fn run_bounded_caps_spawned_workers_at_work_items_and_budget() {
        let spawn_attempts = AtomicUsize::new(0);
        let result = run_bounded_with_spawner(2, 8, None, &|i| i + 5, |scope, worker_id, body| {
            spawn_attempts.fetch_add(1, Ordering::Relaxed);
            spawn_worker_thread(scope, worker_id, body)
        });
        assert_eq!(result, vec![5, 6]);
        // At most min(items=2, budget=8) - 1 = 1 helper thread is spawned.
        assert_eq!(spawn_attempts.load(Ordering::Relaxed), 1);

        let serial_spawns = AtomicUsize::new(0);
        let serial = run_bounded_with_spawner(5, 1, None, &|i| i * 2, |scope, worker_id, body| {
            serial_spawns.fetch_add(1, Ordering::Relaxed);
            spawn_worker_thread(scope, worker_id, body)
        });
        assert_eq!(serial, vec![0, 2, 4, 6, 8]);
        assert_eq!(serial_spawns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn run_bounded_preserves_order_and_drains_on_total_and_partial_spawn_failure() {
        let order = [3usize, 1, 4, 0, 2];

        // Total spawn failure: every helper spawn fails, calling thread drains all.
        let calls: Vec<AtomicUsize> = (0..order.len()).map(|_| AtomicUsize::new(0)).collect();
        let all_fail = run_bounded_with_spawner(
            order.len(),
            4,
            Some(&order),
            &|index| {
                calls[index].fetch_add(1, Ordering::Relaxed);
                index * 3
            },
            |_scope, _worker_id, _body| {
                Err(std::io::Error::other("simulated thread spawn failure"))
            },
        );
        assert_eq!(all_fail, vec![0, 3, 6, 9, 12]);
        assert!(
            calls.iter().all(|c| c.load(Ordering::Relaxed) == 1),
            "every task runs exactly once on total spawn failure"
        );

        // Partial spawn failure: worker 1 spawns, worker 2+ fails.
        let partial_calls: Vec<AtomicUsize> =
            (0..order.len()).map(|_| AtomicUsize::new(0)).collect();
        let partial = run_bounded_with_spawner(
            order.len(),
            4,
            Some(&order),
            &|index| {
                partial_calls[index].fetch_add(1, Ordering::Relaxed);
                index * 7
            },
            |scope, worker_id, body| {
                if worker_id == 1 {
                    spawn_worker_thread(scope, worker_id, body)
                } else {
                    Err(std::io::Error::other("simulated partial spawn failure"))
                }
            },
        );
        assert_eq!(partial, vec![0, 7, 14, 21, 28]);
        assert!(
            partial_calls.iter().all(|c| c.load(Ordering::Relaxed) == 1),
            "every task runs exactly once on partial spawn failure"
        );
    }

    #[test]
    fn run_bounded_provides_large_stack_on_serial_and_spawned_workers() {
        #[inline(never)]
        fn recurse_stack(depth: usize, seed: u8) -> u64 {
            let buf = std::hint::black_box([seed; 4096]);
            if depth == 0 {
                u64::from(buf[0])
            } else {
                u64::from(buf[depth & 4095]) + recurse_stack(depth - 1, seed.wrapping_add(1))
            }
        }

        // 512 frames x 4 KiB > 2 MiB: exceeds default OS child-thread stack sizes
        // (e.g. 512 KiB on macOS) and proves both command and spawned workers get
        // WORKER_STACK_BYTES.
        const DEPTH: usize = 512;
        let expected = on_worker_stack(|| recurse_stack(DEPTH, 1)).expect("command thread");

        for jobs in [1usize, 2] {
            let results = on_worker_stack(move || {
                run_bounded_indexed(4, jobs, |i| recurse_stack(DEPTH, (i as u8) + 1))
            })
            .expect("command thread");
            assert_eq!(results.len(), 4);
            assert_eq!(results[0], expected);
        }
    }

    #[test]
    fn run_bounded_joins_workers_before_propagating_panic() {
        use std::sync::Barrier;

        let barrier = Barrier::new(2);
        let finished_other = AtomicUsize::new(0);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_bounded_indexed(2, 2, |index| {
                barrier.wait();
                if index == 1 {
                    panic!("deliberate worker panic");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                finished_other.fetch_add(1, Ordering::SeqCst);
                index
            })
        }));
        assert!(caught.is_err(), "worker panic must propagate");
        assert_eq!(
            finished_other.load(Ordering::SeqCst),
            1,
            "sibling worker completed and joined before unwind escaped"
        );
    }
}
