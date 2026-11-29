use std::hash::Hash;
use std::mem::ManuallyDrop;
use std::num::NonZero;
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use rustc_data_structures::hash_table::Entry;
use rustc_data_structures::{defer, outline, sharded, sync};
use rustc_errors::FatalError;
use rustc_middle::dep_graph::{
    DepGraphData, DepNode, DepNodeIndex, DepNodeKey, SerializedDepNodeIndex,
};
use rustc_middle::query::{
    ActiveKeyStatus, QueryCache, QueryCycle, QueryJob, QueryJobId, QueryLatch, QueryMode,
    QueryState, QueryVTable, QueryWaiter,
};
use rustc_middle::ty::TyCtxt;
use rustc_middle::ty::tls::{self, ImplicitCtxt};
use rustc_middle::verify_ich::incremental_verify_ich;
use rustc_span::def_id::LOCAL_CRATE;
use rustc_span::{DUMMY_SP, Span};
use rustc_structures::Limit;

use crate::diagnostics::{QueryOverflow, QueryOverflowNote};
use crate::handle_cycle_error;
use crate::incremental::should_verify_loaded_value;
use crate::job::{
    CollectActiveJobsKind, collect_active_query_jobs, find_cycle_in_stack, find_dep_kind_root,
};

#[inline]
fn equivalent_key<K: Eq, V>(k: K) -> impl Fn(&(K, V)) -> bool {
    move |x| x.0 == k
}

/// Record an already obtained result before its cache entry can be observed.
///
/// The callback runs outside cache/query locks. Its record associates the result
/// with this job, not necessarily a fresh provider invocation or a successfully
/// published cache entry. If cache completion panics, the active job is still
/// armed and poisons the query; the failed root cannot certify complete coverage.
/// Cache insertion must still precede removal of the active job and waiter wakeup.
#[inline(always)]
fn complete_query_cache<C: QueryCache>(
    cache: &C,
    key: C::Key,
    value: C::Value,
    index: DepNodeIndex,
    before_visibility: impl FnOnce(),
) {
    before_visibility();
    cache.complete(key, value, index);
}

#[cfg(test)]
mod cache_publication_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use rustc_middle::dep_graph::DepNodeIndex;
    use rustc_middle::query::{QueryCache, SingleCache};
    use rustc_session::query_reads::{DepReadOutcome, QueryReadObserver};

    use super::complete_query_cache;

    #[test]
    fn racing_cache_hit_cannot_precede_result_provenance() {
        let cache = SingleCache::<u32>::default();
        let observer = QueryReadObserver::default();
        let index = DepNodeIndex::from_u32(42);
        let (entered_tx, entered_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let timeout = Duration::from_secs(10);

        std::thread::scope(|scope| {
            let publisher_cache = &cache;
            let publisher_observer = &observer;
            let publisher = scope.spawn(move || {
                complete_query_cache(publisher_cache, (), 123, index, || {
                    // Stop before recording provenance. A cache hit here would
                    // deterministically expose the old publication-before-record race.
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(timeout).unwrap();
                    publisher_observer.result_produced(1, 1, index.as_u32());
                });
            });
            entered_rx.recv_timeout(timeout).unwrap();
            let early_hit = cache.lookup(&());
            // Release and join before asserting, including on the failing old order.
            release_tx.send(()).unwrap();
            publisher.join().unwrap();
            assert!(early_hit.is_none(), "cache became visible before result provenance");
            assert_eq!(cache.lookup(&()), Some((123, index)));
            observer.read(Some(1), Some(2), None, index.as_u32(), DepReadOutcome::TrackedNew);
        });

        let mut receipt = String::new();
        observer.append_json(&mut receipt);
        let produced = receipt.find("\"kind\":\"result_produced\"").unwrap();
        let read = receipt.find("\"kind\":\"dep_read\"").unwrap();
        assert!(produced < read, "cache hit must follow its producer association");
        assert!(receipt.contains("\"records_complete\":true"));
        assert!(receipt.contains("\"semantic_complete\":false"));
    }

    #[test]
    fn absent_capture_preserves_cache_value_and_index() {
        let cache = SingleCache::<u32>::default();
        let index = DepNodeIndex::from_u32(42);
        complete_query_cache(&cache, (), 123, index, || {});
        assert_eq!(cache.lookup(&()), Some((123, index)));
    }
}

#[cold]
#[inline(never)]
fn handle_cycle<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    key: C::Key,
    cycle: QueryCycle<'tcx>,
) -> C::Value {
    let nested;
    {
        let mut nesting = tcx.query_system.cycle_handler_nesting.lock();
        nested = match *nesting {
            0 => false,
            1 => true,
            _ => {
                // Don't print further nested errors to avoid cases of infinite recursion
                tcx.dcx().delayed_bug("doubly nested cycle error").raise_fatal()
            }
        };
        *nesting += 1;
    }
    let _guard = defer(|| *tcx.query_system.cycle_handler_nesting.lock() -= 1);

    let error = handle_cycle_error::create_cycle_error(tcx, &cycle, nested);

    if nested {
        // Avoid custom handlers and only use the robust `create_cycle_error` for nested cycle errors
        handle_cycle_error::default(error)
    } else {
        (query.handle_cycle_error_fn)(tcx, key, cycle, error)
    }
}

/// Signals to waiters that the query is complete.
///
/// This does nothing for single threaded rustc, as there are no concurrent jobs which could be
/// waiting on us.
#[inline]
fn signal_complete(
    job: QueryJob<'_>,
    poison: bool,
    admission: Option<&rustc_session::query_admission::QueryAdmissionJob>,
) {
    if let Some(latch) = job.latch {
        // The active-query shard is already released. Only the Copy token below
        // crosses the existing latch lock, never a recorder/TLS operation.
        let preparation = admission.and_then(|a| a.prepare_latch_readiness());
        let readiness = if poison { None } else { preparation.as_ref().and_then(|p| p.token()) };
        // Set the latch and resume all waiters on it.
        let mut waiters_guard = latch.waiters.lock();
        waiters_guard.readiness = readiness;
        let waiters = waiters_guard.waiters.take().unwrap(); // mark the latch as complete
        let registry = rustc_thread_pool::Registry::current();
        for waiter in waiters {
            rustc_thread_pool::mark_unblocked(&registry);
            if let Some(token) = &waiter.diagnostic_wait {
                token.notify(if poison { "poisoned" } else { "completed" });
            }
            waiter.condvar.notify_one();
        }
        drop(waiters_guard);
        if let Some(preparation) = preparation {
            preparation.finish(!poison);
        }
    }
}

#[cfg(test)]
#[test]
fn latch_completion_keeps_none_done_and_already_ready_without_diagnostic_authority() {
    for poison in [false, true] {
        let latch = QueryLatch::new();
        assert!(latch.waiters.lock().waiters.is_some());
        let job = QueryJob {
            id: QueryJobId(std::num::NonZero::new(1).unwrap()),
            span: rustc_span::DUMMY_SP,
            parent: None,
            latch: Some(latch.clone()),
        };
        signal_complete(job, poison, None);
        assert!(latch.waiters.lock().waiters.is_none());
        assert!(latch.waiters.lock().readiness.is_none());
        let (result, registered, wait_id, readiness) =
            latch_wait_on(&latch, None, rustc_span::DUMMY_SP, None);
        assert!(result.is_ok());
        assert!(!registered);
        assert!(wait_id.is_none());
        assert!(readiness.is_none());
    }
}

/// Guard object representing the responsibility to execute a query job and
/// mark it as completed.
///
/// This will poison the relevant query key if it is dropped without calling
/// [`Self::complete`].
struct ActiveJobGuard<'tcx, K>
where
    K: Eq + Hash + Copy,
{
    state: &'tcx QueryState<'tcx, K>,
    key: K,
    key_hash: u64,
    admission: Option<rustc_session::query_admission::QueryAdmissionJob>,
}

impl<'tcx, K> ActiveJobGuard<'tcx, K>
where
    K: Eq + Hash + Copy,
{
    /// Completes the query by updating the query cache with the `result`,
    /// signals the waiter, and forgets the guard so it won't poison the query.
    fn complete<C>(self, cache: &C, value: C::Value, dep_node_index: DepNodeIndex)
    where
        C: QueryCache<Key = K>,
    {
        // The value and dep-node index are already computed. Publish their producer
        // association before making the value visible to racing cache lookups.
        // Neither the active-query shard nor the cache is locked here.
        complete_query_cache(cache, self.key, value, dep_node_index, || {
            if let Some(admission) = &self.admission {
                admission.result_produced(dep_node_index.as_u32());
            }
        });

        // Keep the resource-owning token outside ManuallyDrop even if latch signaling panics.
        let mut this = ManuallyDrop::new(self);
        let admission = this.admission.take();

        // Drop everything without poisoning the query.
        this.drop_and_maybe_poison(/* poison */ false, admission.as_ref());
        if let Some(admission) = admission {
            admission.complete();
        }
    }

    fn drop_and_maybe_poison(
        &mut self,
        poison: bool,
        admission: Option<&rustc_session::query_admission::QueryAdmissionJob>,
    ) {
        let status = {
            let mut shard = self.state.active.lock_shard_by_hash(self.key_hash);
            match shard.find_entry(self.key_hash, equivalent_key(self.key)) {
                Err(_) => {
                    // Note: we must not panic while holding the lock, because unwinding also looks
                    // at this map, which can result in a double panic. So drop it first.
                    drop(shard);
                    panic!();
                }
                Ok(occupied) => {
                    let ((key, status), vacant) = occupied.remove();
                    if poison {
                        vacant.insert((key, ActiveKeyStatus::Poisoned));
                    }
                    status
                }
            }
        };

        // Also signal the completion of the job, so waiters will continue execution.
        match status {
            ActiveKeyStatus::Started(job) => signal_complete(job, poison, admission),
            ActiveKeyStatus::Poisoned => panic!(),
        }
    }
}

impl<'tcx, K> Drop for ActiveJobGuard<'tcx, K>
where
    K: Eq + Hash + Copy,
{
    #[inline(never)]
    #[cold]
    fn drop(&mut self) {
        // Poison the query so jobs waiting on it panic.
        let admission = self.admission.take();
        self.drop_and_maybe_poison(/* poison */ true, admission.as_ref());
        drop(admission);
        // Fields drop normally here, publishing the poisoned terminal outside all locks.
    }
}

#[cold]
#[inline(never)]
fn find_and_handle_cycle<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    key: C::Key,
    try_execute: QueryJobId,
    span: Span,
) -> (C::Value, Option<DepNodeIndex>) {
    // Ensure there were no errors collecting all active jobs.
    // We need the complete map to ensure we find a cycle to break.
    let job_map = collect_active_query_jobs(tcx, CollectActiveJobsKind::FullNoContention);

    let cycle = find_cycle_in_stack(try_execute, job_map, &current_query_job(), span);
    (handle_cycle(query, tcx, key, cycle), None)
}

/// Awaits for the query job to complete.
fn latch_wait_on<'tcx>(
    latch: &QueryLatch<'tcx>,
    query: Option<QueryJobId>,
    span: Span,
    diagnostic: Option<(
        &rustc_session::query_admission::QueryAdmissionContext,
        QueryJobId,
        Option<QueryJobId>,
    )>,
) -> (
    Result<(), QueryCycle<'tcx>>,
    bool,
    Option<u64>,
    Option<rustc_thread_pool::execution_observer::LatchReadinessToken>,
) {
    // Copy authority before acquiring any latch or pool State lock.
    let binding = diagnostic.and_then(|(context, _, _)| context.admission_binding());
    let mut waiters_guard = latch.waiters.lock();
    let Some(waiters) = &mut waiters_guard.waiters else {
        let readiness = waiters_guard.readiness;
        drop(waiters_guard);
        return (Ok(()), false, None, readiness); // already complete
    };

    let waiter = Arc::new(QueryWaiter {
        diagnostic_wait: diagnostic.and_then(|(context, waitee, consumer)| {
            context.register_wait(waitee.0.get(), consumer.map(|id| id.0.get()), binding)
        }),
        parent: query,
        span,
        cycle: Mutex::new(None),
        condvar: Condvar::new(),
    });

    // We push the waiter on to the `waiters` list. It can be accessed inside the `wait` call
    // below, by 1) the `signal_complete` function or 2) by deadlock detection. Both of these will
    // remove it from the `waiters` list before resuming this thread.
    waiters.push(Arc::clone(&waiter));

    // Awaits the caller on this latch by blocking the current thread. If this detects a deadlock
    // and the deadlock handler wants to resume this thread we have to be in the `wait` call. This
    // is ensured by the deadlock handler getting the waiters lock.
    let mut condvar_returned = 0;
    let mut readiness = None;
    let wait = || {
        waiter.condvar.wait(&mut waiters_guard);
        // Copy only. All v2 recorder work is after this lock and jobserver reacquire.
        readiness = waiters_guard.readiness;
        if let Some(token) = &waiter.diagnostic_wait {
            condvar_returned = token.now();
        }
        // Release the lock before we potentially block when acquiring jobserver token.
        drop(waiters_guard);
    };
    let admission = waiter.diagnostic_wait.as_ref().and_then(|token| {
        token.admission_context(rustc_thread_pool::admission::AdmissionPhase::QueryWaitRelease)
    });
    if let Some(context) = admission {
        rustc_thread_pool::mark_blocked_and_wait_with_context(
            rustc_thread_pool::admission::AdmissionBinding {
                attachment_id: context.attachment_id,
                query_root: context.qualified_wait_id.query_root,
            },
            context.qualified_wait_id.wait_id,
            wait,
        );
    } else {
        rustc_thread_pool::mark_blocked_and_wait(wait);
    }
    if let Some(token) = &waiter.diagnostic_wait {
        token.resumed(condvar_returned);
    }

    // FIXME: Get rid of this lock. We have ownership of the QueryWaiter although another thread
    // may still have a Arc reference so we cannot use Arc::get_mut.
    let mut cycle = waiter.cycle.lock();
    let result = match cycle.take() {
        None => Ok(()),
        Some(cycle) => Err(cycle),
    };
    (result, true, waiter.diagnostic_wait.as_ref().map(|t| t.wait_id()), readiness)
}

#[inline(always)]
fn wait_for_query<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    span: Span,
    key: C::Key,
    key_hash: u64,
    latch: QueryLatch<'tcx>,
    current: Option<QueryJobId>,
    waitee: QueryJobId,
) -> (C::Value, Option<DepNodeIndex>) {
    // For parallel queries, we'll block and wait until the query running
    // in another thread has completed. Record how long we wait in the
    // self-profiler.
    let query_blocked_prof_timer = tcx.prof.query_blocked();

    // With parallel queries we might just have to wait on some other thread.
    let observer = tcx.query_system.jobs.observer();
    let consumer_matches = observer.is_none_or(|observer| {
        current.is_none()
            || tls::with_context(|icx| {
                icx.tcx
                    .query_system
                    .jobs
                    .observer()
                    .is_some_and(|parent| observer.same_context(parent))
            })
    });
    if !consumer_matches {
        if let Some(observer) = observer {
            observer.mark_loss();
        }
    }
    let mut readiness_wait = observer.and_then(|observer| {
        observer.begin_latch_wait(
            waitee.0.get(),
            if consumer_matches { current.map(|id| id.0.get()) } else { None },
        )
    });
    let (result, registered, wait_id, readiness) = latch_wait_on(
        &latch,
        current,
        span,
        observer.map(|observer| (observer, waitee, if consumer_matches { current } else { None })),
    );
    if let Some(guard) = &mut readiness_wait {
        guard.observed(registered, wait_id, readiness);
    }

    match result {
        Ok(()) => {
            let Some((v, index)) = query.cache.lookup(&key) else {
                outline(|| {
                    // We didn't find the query result in the query cache. Check if it was
                    // poisoned due to a panic instead.
                    let shard = query.state.active.lock_shard_by_hash(key_hash);
                    match shard.find(key_hash, equivalent_key(key)) {
                        // The query we waited on panicked. Continue unwinding here.
                        Some((_, ActiveKeyStatus::Poisoned)) => {
                            drop(shard);
                            if let Some(guard) = readiness_wait.take() {
                                guard.failed("poisoned");
                            }
                            FatalError.raise()
                        }
                        _ => panic!(
                            "query '{}' result must be in the cache or the query must be poisoned after a wait",
                            query.name
                        ),
                    }
                })
            };

            if let Some(guard) = readiness_wait.take() {
                guard.consumed();
            }

            tcx.prof.query_cache_hit(index.into());
            query_blocked_prof_timer.finish_with_query_invocation_id(index.into());

            (v, Some(index))
        }
        Err(cycle) => {
            if let Some(guard) = readiness_wait.take() {
                guard.failed("cycle");
            }
            (handle_cycle(query, tcx, key, cycle), None)
        }
    }
}

#[inline]
fn next_job_id<'tcx>(tcx: TyCtxt<'tcx>) -> QueryJobId {
    QueryJobId(
        NonZero::new(tcx.query_system.jobs.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
            .unwrap(),
    )
}

#[inline]
fn current_query_job() -> Option<QueryJobId> {
    tls::with_context(|icx| icx.query)
}

/// Shared main part of both [`execute_query_incr_inner`] and [`execute_query_non_incr_inner`].
#[inline(never)]
fn try_execute_query<'tcx, C: QueryCache, const INCR: bool>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    span: Span,
    key: C::Key,
    dep_node: Option<DepNode>, // `None` for non-incremental, `Some` for incremental
) -> (C::Value, Option<DepNodeIndex>) {
    let key_hash = sharded::make_hash(&key);
    let mut state_lock = query.state.active.lock_shard_by_hash(key_hash);

    // For the parallel compiler we need to check both the query cache and query state structures
    // while holding the state lock to ensure that 1) the query has not yet completed and 2) the
    // query is not still executing. Without checking the query cache here, we can end up
    // re-executing the query since `try_start` only checks that the query is not currently
    // executing, but another thread may have already completed the query and stores it result
    // in the query cache.
    if tcx.sess.opts.jobs.frontend.is_some() {
        if let Some((value, index)) = query.cache.lookup(&key) {
            tcx.prof.query_cache_hit(index.into());
            return (value, Some(index));
        }
    }

    let current_job_id = current_query_job();

    match state_lock.entry(key_hash, equivalent_key(key), |(k, _)| sharded::make_hash(k)) {
        Entry::Vacant(entry) => {
            // Nothing has computed or is computing the query, so we start a new job and insert it
            // in the state map.
            let id = next_job_id(tcx);
            let job = QueryJob::new(id, span, current_job_id);
            entry.insert((key, ActiveKeyStatus::Started(job)));
            let admitted_at = tcx.query_system.jobs.observer().map(|_| std::time::Instant::now());
            // Scheduling still uses current_job_id unchanged. Diagnostic IDs have an
            // independent per-tcx namespace, which must match the inherited TLS context.
            // This comparison is lock-free: only capture the mismatch under the shard.
            let diagnostic_parent_matches =
                tcx.query_system.jobs.observer().is_none_or(|observer| {
                    current_job_id.is_none()
                        || tls::with_context(|icx| {
                            icx.tcx
                                .query_system
                                .jobs
                                .observer()
                                .is_some_and(|parent| observer.same_context(parent))
                        })
                });

            // Drop the lock before we start executing the query.
            drop(state_lock);

            // Set up a guard object that will automatically poison the query if a
            // panic occurs while executing the query (or any intermediate plumbing).
            let mut job_guard =
                ActiveJobGuard { state: &query.state, key, key_hash, admission: None };
            if let (Some(observer), Some(at)) = (tcx.query_system.jobs.observer(), admitted_at) {
                let parent = if diagnostic_parent_matches {
                    current_job_id.map(|id| id.0.get())
                } else {
                    // Never fabricate a receiver-context parent from a foreign TLS job ID.
                    observer.mark_loss();
                    None
                };
                job_guard.admission = Some(observer.admit(id.0.get(), parent, at));
            }

            // Delegate to another function to actually execute the query job.
            let (value, dep_node_index) = if INCR {
                execute_job_incr(query, tcx, key, dep_node.unwrap(), id)
            } else {
                execute_job_non_incr(query, tcx, key, id)
            };

            if query.feedable {
                check_feedable_consistency(tcx, query, key, &value);
            }

            // Tell the guard to insert `value` in the cache and remove the status entry from
            // `query.state`.
            job_guard.complete(&query.cache, value, dep_node_index);

            (value, Some(dep_node_index))
        }
        Entry::Occupied(mut entry) => {
            match &mut entry.get_mut().1 {
                ActiveKeyStatus::Started(job) => {
                    if sync::is_dyn_thread_safe() {
                        // Get the latch out
                        let latch = job.latch.get_or_insert_with(QueryLatch::new).clone();
                        let waitee = job.id;
                        drop(state_lock);

                        // Only call `wait_for_query` if we're using a Rayon thread pool
                        // as it will attempt to mark the worker thread as blocked.
                        wait_for_query(
                            query,
                            tcx,
                            span,
                            key,
                            key_hash,
                            latch,
                            current_job_id,
                            waitee,
                        )
                    } else {
                        let id = job.id;
                        drop(state_lock);

                        // If we are single-threaded we know that we have cycle error,
                        // so we just return the error.
                        find_and_handle_cycle(query, tcx, key, id, span)
                    }
                }
                ActiveKeyStatus::Poisoned => FatalError.raise(),
            }
        }
    }
}

#[inline(always)]
fn check_feedable_consistency<'tcx, C: QueryCache>(
    tcx: TyCtxt<'tcx>,
    query: &'tcx QueryVTable<'tcx, C>,
    key: C::Key,
    value: &C::Value,
) {
    // We should not compute queries that also got a value via feeding.
    // This can't happen, as query feeding adds the very dependencies to the fed query
    // as its feeding query had. So if the fed query is red, so is its feeder, which will
    // get evaluated first, and re-feed the query.
    let Some((cached_value, _)) = query.cache.lookup(&key) else { return };

    let Some(hash_value_fn) = query.hash_value_fn else {
        panic!(
            "no_hash fed query later has its value computed.\n\
            Remove `no_hash` modifier to allow recomputation.\n\
            The already cached value: {}",
            (query.format_value)(&cached_value)
        );
    };

    let (old_hash, new_hash) = tcx.with_stable_hashing_context(|mut hcx| {
        (hash_value_fn(&mut hcx, &cached_value), hash_value_fn(&mut hcx, value))
    });
    let formatter = query.format_value;
    if old_hash != new_hash {
        // We have an inconsistency. This can happen if one of the two
        // results is tainted by errors.
        assert!(
            tcx.dcx().has_errors().is_some(),
            "Computed query value for {:?}({:?}) is inconsistent with fed value,\n\
                computed={:#?}\nfed={:#?}",
            query.dep_kind,
            key,
            formatter(value),
            formatter(&cached_value),
        );
    }
}

fn depth_limit_error<'tcx>(tcx: TyCtxt<'tcx>, job: QueryJobId) {
    let job_map = collect_active_query_jobs(tcx, CollectActiveJobsKind::Full);
    let (span, desc, depth) = find_dep_kind_root(tcx, job, job_map);

    let suggested_limit = match tcx.recursion_limit() {
        Limit(0) => Limit(2),
        limit => limit * 2,
    };

    tcx.dcx().emit_fatal(QueryOverflow {
        span,
        note: QueryOverflowNote { desc, depth },
        suggested_limit,
        crate_name: tcx.crate_name(LOCAL_CRATE),
    });
}

/// Executes a job by changing the `ImplicitCtxt` to point to the new query job while it executes.
#[inline(always)]
fn start_query<'tcx, R>(
    tcx: TyCtxt<'tcx>,
    job_id: QueryJobId,
    depth_limit: bool,
    query_name: &'static str,
    compute: impl FnOnce() -> R,
) -> R {
    tls::with_context(move |icx| {
        if depth_limit && !icx.tcx.recursion_limit().value_within_limit(icx.query_depth) {
            depth_limit_error(icx.tcx, job_id);
        }

        // Update the `ImplicitCtxt` to point to our new query job.
        let icx = ImplicitCtxt {
            query: Some(job_id),
            query_depth: icx.query_depth + if depth_limit { 1 } else { 0 },
            ..*icx
        };

        // Use the `ImplicitCtxt` while we execute the query.
        // Actual execution establishes CPU ownership. Inherited query TLS on a
        // helping worker is deliberately not an authority for this guard.
        let _query_cpu = tcx
            .query_system
            .jobs
            .observer()
            .and_then(|observer| observer.enter_query_execution(job_id.0.get(), query_name))
            .or_else(rustc_thread_pool::execution_observer::suspend_query_execution);
        tls::enter_context(&icx, compute)
    })
}

// Fast path for when incr. comp. is off.
#[inline(always)]
fn execute_job_non_incr<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    key: C::Key,
    job_id: QueryJobId,
) -> (C::Value, DepNodeIndex) {
    debug_assert!(!tcx.dep_graph.is_fully_enabled());

    let prof_timer = tcx.prof.query_provider();
    // Call the query provider.
    let value = start_query(tcx, job_id, query.depth_limit, query.name, || {
        let _provider_timer = crate::provider_stats::provider(query.name, false);
        (query.invoke_provider_fn)(tcx, key)
    });
    let dep_node_index = tcx.dep_graph.next_virtual_depnode_index();
    prof_timer.finish_with_query_invocation_id(dep_node_index.into());

    // Sanity: Fingerprint the key and the result to assert they don't contain anything unhashable.
    if cfg!(debug_assertions) {
        let _ = key.to_fingerprint(tcx);
        if let Some(hash_value_fn) = query.hash_value_fn {
            tcx.with_stable_hashing_context(|mut hcx| {
                hash_value_fn(&mut hcx, &value);
            });
        }
    }

    (value, dep_node_index)
}

#[inline(always)]
fn execute_job_incr<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    key: C::Key,
    dep_node: DepNode,
    job_id: QueryJobId,
) -> (C::Value, DepNodeIndex) {
    let dep_graph_data =
        tcx.dep_graph.data().expect("should always be present in incremental mode");

    if !query.eval_always {
        // The diagnostics for this query will be promoted to the current session during
        // `try_mark_green()`, so we can ignore them here.
        if let Some(ret) = start_query(tcx, job_id, false, query.name, || try {
            let (prev_index, dep_node_index) = dep_graph_data.try_mark_green(tcx, &dep_node)?;
            let value = load_from_disk_or_invoke_provider_green(
                tcx,
                dep_graph_data,
                query,
                key,
                &dep_node,
                prev_index,
                dep_node_index,
            );
            (value, dep_node_index)
        }) {
            return ret;
        }
    }

    let prof_timer = tcx.prof.query_provider();
    let jr_reuse = rustc_data_structures::profiling::jr_reuse_start();

    let (result, dep_node_index) = start_query(tcx, job_id, query.depth_limit, query.name, || {
        // Call the query provider.
        dep_graph_data.with_task(
            dep_node,
            tcx,
            || {
                let _provider_timer = crate::provider_stats::provider(query.name, false);
                (query.invoke_provider_fn)(tcx, key)
            },
            query.hash_value_fn,
        )
    });

    prof_timer.finish_with_query_invocation_id(dep_node_index.into());
    if let Some(start) = jr_reuse {
        let outcome = if query.eval_always {
            // Re-runs by design. Whether it reproduced last session's value
            // separates redundant re-execution from a real change.
            match dep_graph_data.jr_reexecution_outcome(&dep_node, query.hash_value_fn.is_some()) {
                "same" => "eval_always_same",
                "changed" => "eval_always_changed",
                _ => "eval_always",
            }
        } else {
            dep_graph_data.jr_reexecution_outcome(&dep_node, query.hash_value_fn.is_some())
        };
        rustc_data_structures::profiling::jr_reuse_finish(start, query.name, outcome);
    }

    retain_resident_value(tcx, query, dep_node, result);
    (result, dep_node_index)
}

fn retain_resident_value<'tcx, C: QueryCache>(
    tcx: TyCtxt<'tcx>,
    query: &QueryVTable<'tcx, C>,
    dep_node: DepNode,
    value: C::Value,
) {
    if let (Some(insert), Some(hash)) = (query.resident_insert_fn, query.hash_value_fn) {
        let fingerprint = tcx.with_stable_hashing_context(|mut hcx| hash(&mut hcx, &value));
        insert(tcx, dep_node, fingerprint, value);
    }
}

/// Given that the dep node for this query+key is green, obtain a value for it
/// by loading one from disk if possible, or by invoking its query provider if
/// necessary.
#[inline(always)]
fn load_from_disk_or_invoke_provider_green<'tcx, C: QueryCache>(
    tcx: TyCtxt<'tcx>,
    dep_graph_data: &DepGraphData,
    query: &'tcx QueryVTable<'tcx, C>,
    key: C::Key,
    dep_node: &DepNode,
    prev_index: SerializedDepNodeIndex,
    dep_node_index: DepNodeIndex,
) -> C::Value {
    // Note this function can be called concurrently from the same query
    // We must ensure that this is handled correctly.

    debug_assert!(dep_graph_data.is_index_green(prev_index));

    // A green dependency node does not imply that its value was retained:
    // some query values cannot be serialized, and disk loading can miss.
    // Keep that distinction observable without treating ordinary query cache
    // hits (which can be within this session) as cross-session value reuse.
    let _reuse_timer = tcx.prof.generic_activity_with_arg("jr_incremental_green_query", query.name);
    let jr_reuse = rustc_data_structures::profiling::jr_reuse_start();
    let jr_reuse_finish = |outcome| {
        if let Some(start) = jr_reuse {
            rustc_data_structures::profiling::jr_reuse_finish(start, query.name, outcome);
        }
    };

    // try_mark_green has validated dependencies and replayed diagnostics before
    // entering this function. Never consult process RAM before that point.
    if let Some(get) = query.resident_get_fn
        && let Some(value) =
            get(tcx, *dep_node, dep_graph_data.prev_value_fingerprint_of(prev_index))
    {
        // RAM reuse must not bypass incremental result verification.
        incremental_verify_ich(
            tcx,
            dep_graph_data,
            &value,
            prev_index,
            query.hash_value_fn,
            query.format_value,
        );
        retain_resident_value(tcx, query, *dep_node, value);
        jr_reuse_finish("loaded");
        return value;
    }

    // First try to load the result from the on-disk cache. Some things are never cached on disk.
    let try_value = if query.will_cache_on_disk_for_key(key) {
        let prof_timer = tcx.prof.incr_cache_loading();
        let value = (query.try_load_from_disk_fn)(tcx, prev_index);
        prof_timer.finish_with_query_invocation_id(dep_node_index.into());
        value
    } else {
        None
    };
    let loaded = try_value.is_some();
    let (value, verify) = match try_value {
        Some(value) => {
            // This hook counts actual successful query rehydration, not merely
            // the presence of a resident archive or an in-session query hit.
            // Dependencies and diagnostics were validated before this loader.
            if let Some(cache) = &tcx.query_system.on_disk_cache {
                cache.record_resident_query_load(query.name);
            }
            if std::intrinsics::unlikely(tcx.sess.opts.unstable_opts.query_dep_graph) {
                dep_graph_data.mark_debug_loaded_from_disk(*dep_node)
            }

            let verify = should_verify_loaded_value(tcx, dep_graph_data, dep_node.key_fingerprint);

            (value, verify)
        }
        None => {
            // We could not load a result from the on-disk cache, so recompute. The dep-graph for
            // this computation is already in-place, so we can just call the query provider.
            // This is a candidate for a resident value cache, not proof that
            // its elapsed time can all be removed: nested work, verification,
            // relocation and invalidation still need separate accounting.
            let _reuse_timer =
                tcx.prof.generic_activity_with_arg("jr_incremental_green_recompute", query.name);
            let prof_timer = tcx.prof.query_provider();
            let value = tcx.dep_graph.with_ignore(|| {
                let _provider_timer = crate::provider_stats::provider(query.name, true);
                (query.invoke_provider_fn)(tcx, key)
            });
            prof_timer.finish_with_query_invocation_id(dep_node_index.into());

            (value, true)
        }
    };

    if verify {
        // Verify that re-running the query produced a result with the expected hash.
        // This catches bugs in query implementations, turning them into ICEs.
        // For example, a query might sort its result by `DefId` - since `DefId`s are
        // not stable across compilation sessions, the result could get up getting sorted
        // in a different order when the query is re-run, even though all of the inputs
        // (e.g. `DefPathHash` values) were green.
        //
        // See issue #82920 for an example of a miscompilation that would get turned into
        // an ICE by this check
        incremental_verify_ich(
            tcx,
            dep_graph_data,
            &value,
            prev_index,
            query.hash_value_fn,
            query.format_value,
        );
    }

    retain_resident_value(tcx, query, *dep_node, value);
    jr_reuse_finish(if loaded { "loaded" } else { "green_recompute" });
    value
}

/// Checks whether a `tcx.ensure_ok()` query call can
/// return early without actually trying to execute.
///
/// This only makes sense during incremental compilation, because it relies
/// on having the dependency graph (and in some cases a disk-cached value)
/// from the previous incr-comp session.
#[inline(never)]
fn ensure_can_skip_execution<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    dep_node: DepNode,
) -> bool {
    // Queries with `eval_always` should never skip execution.
    if query.eval_always {
        return false;
    }

    match tcx.dep_graph.try_mark_green(tcx, &dep_node) {
        None => {
            // A None return from `try_mark_green` means that this is either
            // a new dep node or that the dep node has already been marked red.
            // Either way, we can't call `dep_graph.read()` as we don't have the
            // DepNodeIndex. We must invoke the query itself. The performance cost
            // this introduces should be negligible as we'll immediately hit the
            // in-memory cache, or another query down the line will.
            false
        }
        Some((_, dep_node_index)) => {
            tcx.dep_graph.read_index(dep_node_index);
            tcx.prof.query_cache_hit(dep_node_index.into());

            // We can skip execution for this key if the
            // node is green. It must have succeeded in the previous
            // session, and therefore would succeed in the current session
            // if executed.
            true
        }
    }
}

/// Called by a macro-generated impl of [`QueryVTable::execute_query_fn`],
/// in non-incremental mode.
#[inline(always)]
pub(super) fn execute_query_non_incr_inner<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    span: Span,
    key: C::Key,
) -> C::Value {
    try_execute_query::<C, false>(query, tcx, span, key, None).0
}

/// Retain the existing core's exact return index for an explicit diagnostic
/// caller. No observation occurs under the core's query/cache/latch locks.
#[inline(always)]
pub(super) fn execute_query_non_incr_observed_inner<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    span: Span,
    key: C::Key,
) -> (C::Value, Option<DepNodeIndex>) {
    try_execute_query::<C, false>(query, tcx, span, key, None)
}

/// Called by a macro-generated impl of [`QueryVTable::execute_query_fn`],
/// in incremental mode.
#[inline(always)]
pub(super) fn execute_query_incr_inner<'tcx, C: QueryCache>(
    query: &'tcx QueryVTable<'tcx, C>,
    tcx: TyCtxt<'tcx>,
    span: Span,
    key: C::Key,
    mode: QueryMode,
) -> Option<C::Value> {
    if rustc_middle::dep_graph::jr_dep_graph_suppressed() {
        return Some(try_execute_query::<C, false>(query, tcx, span, key, None).0);
    }

    let dep_node = DepNode::construct(tcx, query.dep_kind, &key);

    // Check if query execution can be skipped, for `ensure_ok`.
    if let QueryMode::EnsureOk = mode
        && ensure_can_skip_execution(query, tcx, dep_node)
    {
        return None;
    }

    let (result, dep_node_index) =
        try_execute_query::<C, true>(query, tcx, span, key, Some(dep_node));
    if let Some(dep_node_index) = dep_node_index {
        tcx.dep_graph.read_index(dep_node_index)
    }
    Some(result)
}

/// Inner implementation of [`DepKindVTable::force_from_dep_node_fn`][force_fn]
/// for query nodes.
///
/// [force_fn]: rustc_middle::dep_graph::DepKindVTable::force_from_dep_node_fn
pub(crate) fn force_query_dep_node<'tcx, C: QueryCache>(
    tcx: TyCtxt<'tcx>,
    query: &'tcx QueryVTable<'tcx, C>,
    dep_node: DepNode,
) -> bool {
    let Some(key) = C::Key::try_recover_key(tcx, &dep_node) else {
        // We couldn't recover a key from the node's key fingerprint.
        // Tell the caller that we couldn't force the node.
        return false;
    };

    try_execute_query::<C, true>(query, tcx, DUMMY_SP, key, Some(dep_node));

    // We did manage to recover a key and force the node, though it's up to
    // the caller to check whether the node ended up marked red or green.
    true
}
