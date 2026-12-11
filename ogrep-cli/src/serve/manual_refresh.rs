//! Explicit publication barriers. A later caller never joins an already
//! started pass: its edit may be behind that pass's traversal cursor.
use super::*;
use std::sync::Condvar;

const INCOMPLETE: i32 = -32003;
const TIMEOUT: i32 = -32004;

#[derive(Clone, Serialize)]
struct Receipt {
    status: &'static str,
    root: String,
    elapsed_ms: u128,
    num_files: usize,
}

#[derive(Default)]
struct Job {
    result: Mutex<Option<std::result::Result<Receipt, String>>>,
    finished: Condvar,
}

impl Job {
    fn finish(&self, result: std::result::Result<Receipt, String>) {
        *self.result.lock().unwrap() = Some(result);
        self.finished.notify_all();
    }
}

#[derive(Default)]
struct Queue {
    running: bool,
    pending: Option<Arc<Job>>,
}

#[derive(Default)]
pub(super) struct Control {
    queue: Mutex<Queue>,
}

impl Control {
    pub(super) fn status(&self) -> serde_json::Value {
        let queue = self.queue.lock().unwrap();
        serde_json::json!({"running": queue.running, "pending": queue.pending.is_some()})
    }

    fn enqueue(state: &Arc<ServerState>) -> Arc<Job> {
        let mut queue = state.manual_refresh.queue.lock().unwrap();
        let job = Arc::clone(
            queue
                .pending
                .get_or_insert_with(|| Arc::new(Job::default())),
        );
        if !queue.running {
            queue.running = true;
            let worker_state = Arc::clone(state);
            if let Err(error) = thread::Builder::new()
                .name("ogrep-manual-refresh".into())
                .spawn(move || worker(worker_state))
            {
                queue.running = false;
                queue
                    .pending
                    .take()
                    .unwrap()
                    .finish(Err(format!("could not start refresh worker: {error}")));
            }
        }
        job
    }
}

fn worker(state: Arc<ServerState>) {
    loop {
        let job = {
            let mut queue = state.manual_refresh.queue.lock().unwrap();
            match queue.pending.take() {
                Some(job) => job,
                None => {
                    queue.running = false;
                    return;
                }
            }
        };
        // Keep waiters informed even if an internal invariant panics. A poisoned
        // index lock is not healed or reported as a successful refresh.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reconcile(&state)))
            .unwrap_or_else(|_| Err("refresh worker panicked; restart the server".into()));
        job.finish(result);
    }
}

fn reconcile(state: &Arc<ServerState>) -> std::result::Result<Receipt, String> {
    let started = Instant::now();
    // Initial construction does not hold snapshot_gate throughout its build.
    // Recheck after acquiring both mutation locks to avoid overtaking a reload.
    let (refresh, gate) = loop {
        while state.indexing.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(10));
        }
        let refresh = state.stale_refresh_lock.lock().unwrap();
        let gate = state.snapshot_gate.write().unwrap();
        if !state.indexing.load(Ordering::SeqCst) {
            break (refresh, gate);
        }
        drop(gate);
        drop(refresh);
    };
    let root = &state.root;
    let ignorecase = frozen_tracked_membership(state, root);
    #[cfg(test)]
    run_stale_refresh_hook(state, StaleRefreshPhase::BeforeWalk);
    let since = SystemTime::now();
    let mut newly_watched = Vec::new();
    let published = refresh_stale_locked(
        state,
        root,
        &state.index_dir,
        ReconcileScope::Content,
        &mut newly_watched,
        ignorecase,
        true,
    );
    if published {
        reindex_files_in(state, root, &newly_watched, since);
    }
    let membership_changed = tracked_membership_changed(state);
    let complete = published
        && !membership_changed
        && state.unreadable.read().unwrap().is_empty()
        && state.filename_index_ready.load(Ordering::SeqCst)
        && !state.filename_index_dirty.load(Ordering::SeqCst)
        && state.hidden_complete.load(Ordering::SeqCst);
    let result = if complete {
        Ok(Receipt {
            status: "refreshed",
            root: root.to_string_lossy().into_owned(),
            elapsed_ms: started.elapsed().as_millis(),
            num_files: state.index.read().unwrap().num_files(),
        })
    } else {
        Err("refresh incomplete: traversal, reads, coverage or publication failed, or tracked membership changed; see server logs and retry".into())
    };
    drop(gate);
    drop(refresh);
    schedule_tracked_membership_correction(state, root, membership_changed);
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
    /// Bind discovery to a repository; a stale port must not acknowledge a
    /// different server's tree. Callers supply the canonical absolute path.
    root: Option<PathBuf>,
    /// Root-relative paths that were added, changed or deleted. Only these are
    /// read; absent means a pass over the whole tree.
    paths: Option<Vec<String>>,
    /// The writer's publication number that these paths complete.
    generation: Option<u64>,
    /// Publish the index to disk before replying, so `saved_generation`
    /// reaches this generation.
    #[serde(default)]
    save: bool,
    /// Root-relative paths whose bytes must leave every in-memory cache.
    #[serde(default)]
    evict: Vec<String>,
}

fn default_timeout() -> u64 {
    30_000
}

/// A path from the request, checked to stay inside the root.
struct RequestPath {
    relative: String,
    absolute: PathBuf,
}

fn parse_paths(root: &Path, paths: Vec<String>) -> std::result::Result<Vec<RequestPath>, String> {
    paths
        .into_iter()
        .map(|relative| {
            // Segments as written, since `components` drops a `.` silently.
            let inside = relative
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
                && Path::new(&relative)
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_)));
            if !inside {
                return Err(format!(
                    "refresh path {relative:?} must be relative to the root, without . or .. components"
                ));
            }
            let absolute = root.join(&relative);
            Ok(RequestPath {
                relative: relative.replace('\\', "/"),
                absolute,
            })
        })
        .collect()
}

type Failure = (i32, String);

pub(super) fn handle(
    id: Option<serde_json::Value>,
    params: &serde_json::Value,
    state: &Arc<ServerState>,
) -> String {
    let params = if params.is_null() {
        Params {
            timeout_ms: default_timeout(),
            root: None,
            paths: None,
            generation: None,
            save: false,
            evict: Vec::new(),
        }
    } else if !params.is_object() {
        return json_rpc_error(id, -32602, "refresh params must be an object");
    } else {
        match serde_json::from_value::<Params>(params.clone()) {
            Ok(params) => params,
            Err(error) => return json_rpc_error(id, -32602, &error.to_string()),
        }
    };
    if !(1..=300_000).contains(&params.timeout_ms) {
        return json_rpc_error(id, -32602, "timeout_ms must be between 1 and 300000");
    }
    if params.root.as_ref().is_some_and(|root| root != &state.root) {
        return json_rpc_error(id, -32602, "refresh root does not match this server");
    }
    let paths = match params
        .paths
        .map(|paths| parse_paths(&state.root, paths))
        .transpose()
    {
        Ok(paths) => paths,
        Err(error) => return json_rpc_error(id, -32602, &error),
    };
    let evict = match parse_paths(&state.root, params.evict) {
        Ok(evict) => evict,
        Err(error) => return json_rpc_error(id, -32602, &error),
    };
    let deadline = Instant::now() + Duration::from_millis(params.timeout_ms);
    let receipt = match &paths {
        None => wait_for_full_pass(state, deadline),
        Some(paths) => apply_paths(state, paths, deadline),
    }
    .and_then(|receipt| {
        evict_cached(state, &evict);
        if let Some(generation) = params.generation {
            state.generations.apply(generation);
        }
        if params.save {
            let _refresh = state.stale_refresh_lock.lock().unwrap();
            if !persist_pending_index_changes(state) {
                return Err((
                    INCOMPLETE,
                    "refresh applied but the save failed; see server logs and retry".into(),
                ));
            }
        }
        Ok(receipt)
    });
    match receipt {
        Ok(receipt) => {
            let mut result = serde_json::to_value(receipt).unwrap();
            result["generation"] = params.generation.into();
            result["applied_generation"] = state.generations.applied().into();
            result["saved_generation"] = state.generations.saved().into();
            json_rpc_result(id, result)
        }
        Err((code, message)) => json_rpc_error(id, code, &message),
    }
}

fn wait_for_full_pass(
    state: &Arc<ServerState>,
    deadline: Instant,
) -> std::result::Result<Receipt, Failure> {
    let job = Control::enqueue(state);
    let mut result = job.result.lock().unwrap();
    loop {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        if let Some(result) = result.as_ref() {
            return result.clone().map_err(|error| (INCOMPLETE, error));
        }
        result = job
            .finished
            .wait_timeout(result, deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            .0;
    }
}

fn timed_out() -> Failure {
    (
        TIMEOUT,
        "refresh wait timed out; the pass may still complete; retry before relying on indexed freshness".into(),
    )
}

/// Read only `paths`, through the watcher's event path.
///
/// Falls back to a full pass when a path changes ignore rules or is, or was, a
/// directory: the event path settles those on a background thread, and the
/// reply must not precede the work.
fn apply_paths(
    state: &Arc<ServerState>,
    paths: &[RequestPath],
    deadline: Instant,
) -> std::result::Result<Receipt, Failure> {
    let started = Instant::now();
    // Events during the initial build or before the first ignore matcher are
    // deferred or dropped. Holding the refresh lock keeps a reload from
    // starting another build while the paths are applied.
    let refresh = loop {
        while state.indexing.load(Ordering::SeqCst)
            || state.gitignore_pending.load(Ordering::SeqCst)
        {
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            thread::sleep(Duration::from_millis(10));
        }
        let refresh = state.stale_refresh_lock.lock().unwrap();
        if !state.indexing.load(Ordering::SeqCst) && !state.gitignore_pending.load(Ordering::SeqCst)
        {
            break refresh;
        }
    };
    let root = &state.root;
    let absolute: Vec<PathBuf> = paths.iter().map(|path| path.absolute.clone()).collect();
    let needs_full_pass = changes_ignore_rules(state, root, &absolute)
        || paths.iter().any(|path| {
            is_real_dir(&path.absolute)
                || (!path.absolute.exists() && has_indexed_descendant(state, &path.relative))
        });
    if needs_full_pass {
        drop(refresh);
        return wait_for_full_pass(state, deadline);
    }
    for path in &absolute {
        let event = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Any,
            )),
            paths: vec![path.clone()],
            attrs: Default::default(),
        };
        handle_fs_event_with(state, root, &event, false);
    }
    drop(refresh);
    // The event path keeps what it could not read, or retries it later; a
    // receipt must do neither.
    let unreadable = state.unreadable.read().unwrap();
    let evidence = state.file_evidence.read().unwrap();
    if let Some(path) = paths.iter().find(|path| {
        unreadable.contains_key(&path.relative)
            || evidence
                .stamp(&path.relative)
                .is_some_and(awaits_reindex_retry)
            || std::fs::metadata(&path.absolute).is_err_and(|error| !proves_ineligible(&error))
    }) {
        return Err((
            INCOMPLETE,
            format!(
                "refresh incomplete: could not read {:?}; see server logs and retry",
                path.relative
            ),
        ));
    }
    Ok(Receipt {
        status: "refreshed",
        root: root.to_string_lossy().into_owned(),
        elapsed_ms: started.elapsed().as_millis(),
        num_files: state.index.read().unwrap().num_files(),
    })
}

/// Purge support: drop cached bytes of `paths` whether or not they are still
/// indexed.
fn evict_cached(state: &ServerState, paths: &[RequestPath]) {
    if paths.is_empty() {
        return;
    }
    // Cache invalidation requires the index write lock; see
    // `invalidate_cached_paths_locked`.
    #[allow(clippy::readonly_write_lock)]
    let _index = state.index.write().unwrap();
    invalidate_cached_paths_locked(state, paths.iter().map(|path| path.relative.as_str()));
    let mut recent = state.recent_reindexes.lock().unwrap();
    for path in paths {
        recent.pop(&path.relative);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, Arc<ServerState>) {
        let tmp = TempDir::new().unwrap();
        let mut state =
            super::super::tests::test_server_state(tmp.path(), &tmp.path().join(".ogrep"));
        let unique = Arc::get_mut(&mut state).unwrap();
        unique.watch_enabled = false;
        unique.no_require_git = true;
        (tmp, state)
    }

    fn rpc(state: &Arc<ServerState>, timeout: u64) -> serde_json::Value {
        let (response, permit) = process_request(
            &serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "refresh", "params": {"timeout_ms": timeout}}).to_string(),
            state,
        );
        assert!(permit.is_none());
        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["id"], 7);
        value
    }

    fn refresh(state: &Arc<ServerState>) {
        let value = rpc(state, 5000);
        assert_eq!(value["result"]["status"], "refreshed", "{value}");
    }

    fn hit(state: &Arc<ServerState>, pattern: &str, expected: u64) {
        let value: serde_json::Value = serde_json::from_str(&handle_search(
            None,
            &serde_json::json!({"pattern": pattern}),
            state,
        ))
        .unwrap();
        assert_eq!(value["result"]["num_matches"], expected, "{value}");
    }

    fn wait(job: &Job) -> std::result::Result<Receipt, String> {
        let (result, _) = job
            .finished
            .wait_timeout_while(
                job.result.lock().unwrap(),
                Duration::from_secs(5),
                |result| result.is_none(),
            )
            .unwrap();
        result.clone().expect("refresh worker must settle")
    }

    #[test]
    fn refresh_publishes_completed_edits_and_membership_in_every_mode() {
        for mode in ["disabled", "native", "poll"] {
            let (tmp, mut state) = fixture();
            let unique = Arc::get_mut(&mut state).unwrap();
            unique.watch_enabled = mode != "disabled";
            unique.refresh = RefreshControl::new(
                if mode == "poll" {
                    WatchMode::Poll
                } else {
                    WatchMode::Auto
                },
                Duration::from_secs(120),
                8192,
            );
            let root = tmp.path();
            std::fs::write(root.join("old.rs"), "original_marker\n").unwrap();
            std::fs::write(root.join("deleted.rs"), "deleted_marker\n").unwrap();
            refresh(&state);
            std::fs::rename(root.join("old.rs"), root.join("renamed.rs")).unwrap();
            std::fs::write(root.join("renamed.rs"), "replacement_marker\n").unwrap();
            std::fs::remove_file(root.join("deleted.rs")).unwrap();
            std::fs::write(root.join("new.rs"), "created_marker\n").unwrap();
            std::fs::write(root.join("excluded.rs"), "excluded_marker\n").unwrap();
            std::fs::write(root.join(".ignore"), "excluded.rs\n").unwrap();
            std::fs::write(root.join("asset.bin"), [0, 1, 2]).unwrap();
            refresh(&state);
            hit(&state, "replacement_marker", 1);
            hit(&state, "created_marker", 1);
            for absent in ["original_marker", "deleted_marker", "excluded_marker"] {
                hit(&state, absent, 0);
            }
            let value: serde_json::Value =
                serde_json::from_str(&handle_files(None, &serde_json::Value::Null, &state))
                    .unwrap();
            assert_eq!(
                value["result"]["files"],
                serde_json::json!(["asset.bin", "new.rs", "renamed.rs"]),
                "{mode}: {value}"
            );
        }
    }

    #[test]
    fn refresh_rereads_even_matching_evidence_and_memoized_failures() {
        let (tmp, state) = fixture();
        let path = tmp.path().join("source.rs");
        std::fs::write(&path, "original_marker\n").unwrap();
        refresh(&state);
        let old_time = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, "replaced_marker\n").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        // Model a filesystem whose observed evidence cannot distinguish the
        // two contents. The published postings deliberately remain original.
        let version = builder::file_version(&std::fs::metadata(&path).unwrap());
        state.file_evidence.write().unwrap().insert_verified(
            "source.rs".into(),
            version.stamp().clone(),
            None,
            Some(version.clone()),
        );
        state
            .unreadable
            .write()
            .unwrap()
            .insert("source.rs".into(), Some(version));
        refresh(&state);
        hit(&state, "replaced_marker", 1);
        hit(&state, "original_marker", 0);
        assert!(state.unreadable.read().unwrap().is_empty());
    }

    #[test]
    fn refresh_read_failure_is_an_error_and_retry_can_succeed() {
        let (tmp, state) = fixture();
        let path = tmp.path().join("source.rs");
        std::fs::write(&path, "original_marker\n").unwrap();
        refresh(&state);
        let vanished = path.clone();
        *state.stale_refresh_hook.lock().unwrap() = Some(Arc::new(move |phase| {
            if matches!(phase, StaleRefreshPhase::AfterMatcherPublish) {
                std::fs::remove_file(&vanished).unwrap();
            }
        }));
        let value = rpc(&state, 5000);
        assert_eq!(value["error"]["code"], INCOMPLETE, "{value}");
        *state.stale_refresh_hook.lock().unwrap() = None;
        std::fs::write(path, "recovered_marker\n").unwrap();
        refresh(&state);
        hit(&state, "recovered_marker", 1);
    }

    #[test]
    fn failed_publication_cannot_return_a_refresh_receipt() {
        let (tmp, state) = fixture();
        let path = tmp.path().join("source.rs");
        std::fs::write(&path, "original_marker\n").unwrap();
        refresh(&state);
        let evidence = state.file_evidence.read().unwrap().clone();
        // Fail the atomic publisher's backup-directory creation after the
        // content delta has been built, without depending on user permissions.
        let retired = state.index_dir.join(".retired");
        std::fs::remove_dir_all(&retired).unwrap();
        std::fs::write(&retired, "block publication").unwrap();
        std::fs::write(&path, "replacement_marker\n").unwrap();
        let value = rpc(&state, 5000);
        assert_eq!(value["error"]["code"], INCOMPLETE, "{value}");
        assert_eq!(state.file_evidence.read().unwrap().stamps, evidence.stamps);
        hit(&state, "replacement_marker", 0);
        std::fs::remove_file(retired).unwrap();
        refresh(&state);
        hit(&state, "replacement_marker", 1);
    }

    #[test]
    fn refresh_can_publish_an_empty_tree_after_deletion() {
        let (tmp, state) = fixture();
        let path = tmp.path().join("source.rs");
        std::fs::write(&path, "original_marker\n").unwrap();
        refresh(&state);
        std::fs::remove_file(path).unwrap();
        refresh(&state);
        hit(&state, "original_marker", 0);
        let value: serde_json::Value =
            serde_json::from_str(&handle_files(None, &serde_json::Value::Null, &state)).unwrap();
        assert_eq!(value["result"]["files"], serde_json::json!([]));
        refresh(&state);
    }

    #[test]
    fn calls_during_a_walk_join_one_later_pass_and_status_stays_available() {
        let (tmp, state) = fixture();
        std::fs::write(tmp.path().join("first.rs"), "first_marker\n").unwrap();
        let (arrived, started) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let released = Mutex::new(released);
        let passes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&passes);
        *state.stale_refresh_hook.lock().unwrap() = Some(Arc::new(move |phase| {
            if matches!(phase, StaleRefreshPhase::AfterMatcherPublish)
                && count.fetch_add(1, Ordering::SeqCst) == 0
            {
                arrived.send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
        }));
        let first = Control::enqueue(&state);
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        std::fs::write(tmp.path().join("later.rs"), "later_marker\n").unwrap();
        let next = Control::enqueue(&state);
        let shared = Control::enqueue(&state);
        assert!(!Arc::ptr_eq(&first, &next));
        assert!(Arc::ptr_eq(&next, &shared));
        let value: serde_json::Value = serde_json::from_str(&handle_status(None, &state)).unwrap();
        assert_eq!(
            value["result"]["manual_refresh"],
            serde_json::json!({"running": true, "pending": true})
        );
        release.send(()).unwrap();
        assert_eq!(wait(&first).unwrap().num_files, 1);
        assert_eq!(wait(&next).unwrap().num_files, 2);
        assert_eq!(passes.load(Ordering::SeqCst), 2);
        hit(&state, "later_marker", 1);
    }

    #[test]
    fn timeout_covers_initial_build_wait_and_does_not_acknowledge_success() {
        let (tmp, state) = fixture();
        std::fs::write(tmp.path().join("source.rs"), "after_build_marker\n").unwrap();
        state.indexing.store(true, Ordering::SeqCst);
        let value = rpc(&state, 10);
        assert_eq!(value["error"]["code"], TIMEOUT, "{value}");
        state.indexing.store(false, Ordering::SeqCst);
        refresh(&state);
        hit(&state, "after_build_marker", 1);
    }

    #[test]
    fn invalid_refresh_parameters_do_not_schedule_work() {
        let (_tmp, state) = fixture();
        for params in [
            serde_json::json!({"timeout_ms": 0}),
            serde_json::json!({"timeout_ms": 300001}),
            serde_json::json!({"timeout_ms": -1}),
            serde_json::json!({"timeout_ms": "100"}),
            serde_json::json!({"typo": 1}),
            serde_json::json!([]),
            serde_json::json!({"root": "/not/the/served/root"}),
        ] {
            let value: serde_json::Value =
                serde_json::from_str(&handle(None, &params, &state)).unwrap();
            assert_eq!(value["error"]["code"], -32602, "{value}");
        }
        assert_eq!(
            state.manual_refresh.status(),
            serde_json::json!({"running": false, "pending": false})
        );
    }

    fn refresh_with(state: &Arc<ServerState>, params: serde_json::Value) -> serde_json::Value {
        let value: serde_json::Value = serde_json::from_str(&handle(None, &params, state)).unwrap();
        assert_eq!(value["result"]["status"], "refreshed", "{value}");
        value["result"].clone()
    }

    fn status(state: &Arc<ServerState>) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(&handle_status(None, state)).unwrap()["result"]
            .clone()
    }

    /// Replace `path` through a new inode with bytes of the same length and
    /// the old mtime, so no size or time evidence tells the versions apart.
    fn replace_same_size(path: &Path, contents: &str) {
        let old = std::fs::metadata(path).unwrap();
        assert_eq!(old.len(), contents.len() as u64);
        let staged = path.with_extension("staged");
        std::fs::write(&staged, contents).unwrap();
        File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old.modified().unwrap()))
            .unwrap();
        std::fs::rename(&staged, path).unwrap();
    }

    #[test]
    fn paths_refresh_applies_listed_changes_and_reads_nothing_else() {
        for mode in ["disabled", "native", "poll"] {
            let (tmp, mut state) = fixture();
            let unique = Arc::get_mut(&mut state).unwrap();
            unique.watch_enabled = mode != "disabled";
            unique.refresh = RefreshControl::new(
                if mode == "poll" {
                    WatchMode::Poll
                } else {
                    WatchMode::Auto
                },
                Duration::from_secs(120),
                8192,
            );
            let root = tmp.path();
            std::fs::write(root.join("changed.rs"), "changed_aaa\n").unwrap();
            std::fs::write(root.join("deleted.rs"), "deleted_marker\n").unwrap();
            std::fs::write(root.join("other.rs"), "other_old\n").unwrap();
            refresh(&state);
            replace_same_size(&root.join("changed.rs"), "changed_bbb\n");
            std::fs::remove_file(root.join("deleted.rs")).unwrap();
            std::fs::write(root.join("added.rs"), "added_marker\n").unwrap();
            // Changed on disk but not listed: a paths refresh must not see it.
            std::fs::write(root.join("other.rs"), "other_new\n").unwrap();

            let result = refresh_with(
                &state,
                serde_json::json!({
                    "paths": ["added.rs", "changed.rs", "deleted.rs"],
                    "generation": 7,
                }),
            );
            assert_eq!(result["generation"], 7, "{mode}");
            assert_eq!(result["applied_generation"], 7, "{mode}");
            assert_eq!(result["saved_generation"], 0, "{mode}");
            hit(&state, "added_marker", 1);
            hit(&state, "changed_bbb", 1);
            hit(&state, "changed_aaa", 0);
            hit(&state, "deleted_marker", 0);
            // Search confirms candidates on disk, so the index's view shows as
            // the new bytes not being found at all.
            hit(&state, "other_new", 0);
            let status = status(&state);
            assert_eq!(status["applied_generation"], 7, "{mode}");
            assert_eq!(status["saved_generation"], 0, "{mode}");
        }
    }

    #[test]
    fn generations_never_move_backwards_and_an_empty_list_still_applies_one() {
        let (_tmp, state) = fixture();
        refresh(&state);
        let result = refresh_with(&state, serde_json::json!({"paths": [], "generation": 9}));
        assert_eq!(result["applied_generation"], 9);
        // A replay of an older generation is applied but does not rewind.
        let result = refresh_with(&state, serde_json::json!({"paths": [], "generation": 4}));
        assert_eq!(result["generation"], 4);
        assert_eq!(result["applied_generation"], 9);
        // A full pass also acknowledges a generation.
        let result = refresh_with(&state, serde_json::json!({"generation": 10}));
        assert_eq!(result["applied_generation"], 10);
    }

    #[test]
    fn save_records_the_generation_and_a_restarted_server_reports_it() {
        let (tmp, state) = fixture();
        let root = tmp.path();
        refresh(&state);
        std::fs::write(root.join("saved.rs"), "saved_marker\n").unwrap();
        let result = refresh_with(
            &state,
            serde_json::json!({"paths": ["saved.rs"], "generation": 3, "save": true}),
        );
        assert_eq!(result["saved_generation"], 3);
        std::fs::write(root.join("unsaved.rs"), "unsaved_marker\n").unwrap();
        let result = refresh_with(
            &state,
            serde_json::json!({"paths": ["unsaved.rs"], "generation": 4}),
        );
        assert_eq!(result["applied_generation"], 4);
        assert_eq!(result["saved_generation"], 3);
        drop(state);

        let restarted = super::super::tests::test_server_state(root, &root.join(".ogrep"));
        let status = status(&restarted);
        assert_eq!(status["saved_generation"], 3);
        assert_eq!(status["applied_generation"], 3);
    }

    #[test]
    fn evict_drops_cached_contents() {
        let (tmp, state) = fixture();
        std::fs::write(tmp.path().join("secret.rs"), "secret_marker\n").unwrap();
        refresh(&state);
        hit(&state, "secret_marker", 1);
        assert_eq!(status(&state)["cache_size"], 1);
        refresh_with(
            &state,
            serde_json::json!({"paths": [], "evict": ["secret.rs"]}),
        );
        assert_eq!(status(&state)["cache_size"], 0);
    }

    #[test]
    fn a_listed_ignore_file_runs_a_full_pass_before_the_reply() {
        let (tmp, state) = fixture();
        let root = tmp.path();
        std::fs::write(root.join("hidden_by_rule.rs"), "rule_marker\n").unwrap();
        refresh(&state);
        std::fs::write(root.join(".ignore"), "hidden_by_rule.rs\n").unwrap();
        refresh_with(&state, serde_json::json!({"paths": [".ignore"]}));
        hit(&state, "rule_marker", 0);
    }

    #[test]
    fn paths_outside_the_root_are_rejected() {
        let (_tmp, state) = fixture();
        for params in [
            serde_json::json!({"paths": ["../escape.rs"]}),
            serde_json::json!({"paths": ["/etc/passwd"]}),
            serde_json::json!({"paths": ["a/./b.rs"]}),
            serde_json::json!({"paths": [""]}),
            serde_json::json!({"evict": ["../escape.rs"]}),
            serde_json::json!({"generation": -1}),
            serde_json::json!({"save": "yes"}),
        ] {
            let value: serde_json::Value =
                serde_json::from_str(&handle(None, &params, &state)).unwrap();
            assert_eq!(value["error"]["code"], -32602, "{params}: {value}");
        }
    }

    #[test]
    fn refresh_bypasses_occupied_search_slots() {
        let (tmp, state) = fixture();
        std::fs::write(tmp.path().join("source.rs"), "control_marker\n").unwrap();
        let _held: Vec<_> = (0..4)
            .map(|_| state.searches.acquire(Duration::ZERO).unwrap())
            .collect();
        refresh(&state);
        hit(&state, "control_marker", 1);
    }
}
