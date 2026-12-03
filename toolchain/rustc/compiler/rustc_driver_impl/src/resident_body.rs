//! In-memory live-`TyCtxt` body-edit fast path for resident `jr-rustc` sessions.
//!
//! After a clean metadata-only check or eligible link-only binary/test compilation,
//! a resident worker can
//! park its live `TyCtxt` and retained `Resolver` inside `create_and_enter_global_ctxt`
//! on a dedicated thread. When the next request arrives with the same compiler
//! arguments, cwd, and verified external dependency manifest:
//!
//! 1. All tracked local source files are stat'd (~1ms).
//! 2. Changed files are diffed against their retained text (<0.1ms).
//! 3. Comment/whitespace-only edits return immediately (~5-20ms).
//! 4. Pure function-body edits to non-generic, non-`#[inline]`, non-`const`,
//!    non-RPIT functions are re-parsed, re-resolved via the retained `Resolver`,
//!    re-lowered for that single owner, and re-checked via `tcx.typeck(def_id)`
//!    + `tcx.mir_borrowck(def_id)` in-memory (~15-40ms total).
//! 5. Link-only sessions recollect the mono graph (including fresh plain closures),
//!    recompile changed CGUs, and relink retained objects. A changed CGU name set
//!    falls back to a full compile before any retained objects are overwritten.
//! 6. Any edit outside an eligible function body (or using unsupported body
//!    constructs such as macros/special closures/nested items) shuts down the parked
//!    context cleanly and falls back to a full compile.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use rustc_hir as hir;
use rustc_hir::def::DefKind;
use rustc_hir::def_id::{DefId, LOCAL_CRATE, LocalDefId};
use rustc_interface::passes;
use rustc_lexer::{FrontmatterAllowed, TokenKind};
use rustc_middle::middle::resolve::AstOwner;
use rustc_middle::ty::TyCtxt;
use rustc_parse::lexer::StripTokens;
use rustc_parse::parser::{AllowConstBlockItems, ForceCollect};
use rustc_span::{FileName, Pos};

/// Command sent from the resident request loop to the parked `TyCtxt` thread.
pub(crate) enum RecheckCmd {
    TryFastRecheck,
    Shutdown,
}

/// Outcome reported back from the parked `TyCtxt` thread for a single request.
pub(crate) enum RecheckOutcome {
    /// Request was fully handled in-memory; the `TyCtxt` remains parked.
    Done { status: i32, reason: &'static str },
    /// Request cannot use the fast path; the parked thread is exiting and dropping `GlobalCtxt`.
    Fallback { reason: &'static str },
}

/// Initial handshake from the compiler thread back to `resident_cargo.rs`.
pub(crate) enum InitialDone {
    /// The initial check succeeded and parked its live `TyCtxt` for reuse.
    Parked { status: i32 },
    /// The compiler completed (or failed) without parking.
    Finished { status: i32 },
}

/// Handle held by `resident_cargo.rs` while a live `TyCtxt` is parked.
pub(crate) struct ParkedCheckHandle {
    argv: Vec<String>,
    cwd: PathBuf,
    cmd_tx: Sender<RecheckCmd>,
    outcome_rx: Receiver<RecheckOutcome>,
    join: Option<JoinHandle<()>>,
}

impl ParkedCheckHandle {
    pub(crate) fn matches(&self, argv: &[String], cwd: &Path) -> bool {
        self.argv == argv && self.cwd == cwd
    }

    pub(crate) fn try_fast_recheck(&mut self) -> RecheckOutcome {
        if self.cmd_tx.send(RecheckCmd::TryFastRecheck).is_err() {
            self.join_inner();
            return RecheckOutcome::Fallback { reason: "parked-thread-exited" };
        }
        match self.outcome_rx.recv() {
            Ok(outcome @ RecheckOutcome::Done { .. }) => outcome,
            Ok(outcome @ RecheckOutcome::Fallback { .. }) => {
                self.join_inner();
                outcome
            }
            Err(_) => {
                self.join_inner();
                RecheckOutcome::Fallback { reason: "parked-thread-disconnected" }
            }
        }
    }

    pub(crate) fn shutdown(mut self) {
        let _ = self.cmd_tx.send(RecheckCmd::Shutdown);
        self.join_inner();
    }

    fn join_inner(&mut self) {
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParkedCheckHandle {
    fn drop(&mut self) {
        if self.join.is_some() {
            let _ = self.cmd_tx.send(RecheckCmd::Shutdown);
            self.join_inner();
        }
    }
}

struct ParkSlot {
    initial_tx: Option<Sender<InitialDone>>,
    cmd_rx: Receiver<RecheckCmd>,
    outcome_tx: Sender<RecheckOutcome>,
}

/// Active resident park slot for the single in-flight request in this worker.
/// Uses an `AtomicPtr` (rather than `thread_local!`) because `compiler_entrypoint`
/// enters `rustc_interface::run_compiler` on its own worker thread.
static JR_PARK_SLOT: AtomicPtr<ParkSlot> = AtomicPtr::new(std::ptr::null_mut());

/// Returns true if `argv` looks like a metadata-only `cargo check` invocation
/// eligible for live-`TyCtxt` parking.
pub(crate) fn is_check_argv(argv: &[String]) -> bool {
    if matches!(
        std::env::var_os("JUSTRUST_RESIDENT_BODY_FASTPATH")
            .as_deref()
            .and_then(|v| v.to_str()),
        Some("0" | "off" | "false" | "no")
    ) {
        return false;
    }
    let mut has_metadata = false;
    let mut has_link = false;
    let mut is_test_or_bin = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--test" || arg == "--crate-type=bin" {
            is_test_or_bin = true;
        } else if arg == "--crate-type" && argv.get(i + 1).map(|s| s.as_str()) == Some("bin") {
            is_test_or_bin = true;
        }
        let emit_val = if let Some(val) = arg.strip_prefix("--emit=") {
            Some(val)
        } else if arg == "--emit" {
            i += 1;
            argv.get(i).map(|s| s.as_str())
        } else {
            None
        };
        if let Some(val) = emit_val {
            for part in val.split(',') {
                let kind = part.split('=').next().unwrap_or(part);
                match kind {
                    "metadata" => has_metadata = true,
                    "link" => has_link = true,
                    "dep-info" => {}
                    _ => return false,
                }
            }
        }
        i += 1;
    }
    (has_metadata && !has_link) || (has_link && !has_metadata && is_test_or_bin)
}

/// Spawns a compiler thread with a live-`TyCtxt` park slot installed.
/// Returns `(status, Option<ParkedCheckHandle>)`.
pub(crate) fn run_and_maybe_park(
    argv: Vec<String>,
    cwd: PathBuf,
    run: impl FnOnce(&[String]) -> i32 + Send + 'static,
) -> (i32, Option<ParkedCheckHandle>) {
    let (initial_tx, initial_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (outcome_tx, outcome_rx) = mpsc::channel();

    let thread_argv = argv.clone();
    let join = std::thread::Builder::new()
        .name("jr-resident-check".to_owned())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let mut slot = ParkSlot {
                initial_tx: Some(initial_tx),
                cmd_rx,
                outcome_tx,
            };
            struct SlotGuard;
            impl Drop for SlotGuard {
                fn drop(&mut self) {
                    JR_PARK_SLOT.store(std::ptr::null_mut(), Ordering::Release);
                }
            }
            let slot_ptr: *mut ParkSlot = &mut slot;
            JR_PARK_SLOT.store(slot_ptr, Ordering::Release);
            let _guard = SlotGuard;

            let status = run(&thread_argv);

            // Clear thread-local before inspecting slot.
            drop(_guard);
            if let Some(tx) = slot.initial_tx.take() {
                let _ = tx.send(InitialDone::Finished { status });
            }
        })
        .expect("failed to spawn resident check thread");

    match initial_rx.recv() {
        Ok(InitialDone::Parked { status }) => (
            status,
            Some(ParkedCheckHandle { argv, cwd, cmd_tx, outcome_rx, join: Some(join) }),
        ),
        Ok(InitialDone::Finished { status }) => {
            let _ = join.join();
            (status, None)
        }
        Err(_) => {
            let _ = join.join();
            (101, None)
        }
    }
}

/// Returns true if the resident worker has an active park slot.
pub(crate) fn has_park_slot() -> bool {
    !JR_PARK_SLOT.load(Ordering::Acquire).is_null()
}

/// Called from `rustc_driver_impl/src/lib.rs` inside `create_and_enter_global_ctxt`
/// after `.rmeta` and `.d` have been emitted for a clean metadata-only check build.
///
/// Signals the resident loop that Request 1 succeeded, then parks inside `|tcx|`
/// handling body-only rechecks until a non-body edit or shutdown arrives.
pub(crate) struct ParkedLinkState<'a> {
    joined: rustc_interface::JoinedLinker,
    codegen_backend: &'a dyn rustc_codegen_ssa::traits::CodegenBackend,
    cgu_map: rustc_data_structures::fx::FxHashMap<LocalDefId, rustc_span::Symbol>,
}

impl<'a> Drop for ParkedLinkState<'a> {
    fn drop(&mut self) {
        self.joined.jr_cleanup_objects();
    }
}

pub(crate) fn park_live_tcx<'tcx>(tcx: TyCtxt<'tcx>) {
    park_live_tcx_inner(tcx, None);
}

pub(crate) fn park_live_tcx_with_link<'tcx>(
    tcx: TyCtxt<'tcx>,
    joined: rustc_interface::JoinedLinker,
    codegen_backend: &dyn rustc_codegen_ssa::traits::CodegenBackend,
) {
    let mut cgu_map = rustc_data_structures::fx::FxHashMap::default();
    let cgus = tcx.collect_and_partition_mono_items(()).codegen_units;
    for cgu in cgus {
        let name = cgu.name();
        for (item, _) in cgu.items() {
            if let rustc_middle::mono::MonoItem::Fn(instance) = item {
                if instance.args.is_empty()
                    && let Some(local_def_id) = instance.def_id().as_local()
                {
                    cgu_map.insert(local_def_id, name);
                }
            }
        }
    }
    park_live_tcx_inner(
        tcx,
        Some(ParkedLinkState { joined, codegen_backend, cgu_map }),
    );
}

fn park_live_tcx_inner<'tcx>(tcx: TyCtxt<'tcx>, mut link_state: Option<ParkedLinkState<'_>>) {
    let slot_ptr = JR_PARK_SLOT.load(Ordering::Acquire);
    if slot_ptr.is_null() {
        return;
    }
    // SAFETY: `slot_ptr` lives on the stack of `run_and_maybe_park`'s spawned
    // thread for the entire lifetime of `run(&thread_argv)`.
    let slot = unsafe { &mut *slot_ptr };
    let Some(initial_tx) = slot.initial_tx.take() else {
        return;
    };

    let mut index = CrateBodyIndex::build(tcx);

    // Notify `resident_cargo.rs` that the initial check completed cleanly and
    // this thread is now parked with live `TyCtxt` + retained `Resolver`.
    if initial_tx.send(InitialDone::Parked { status: 0 }).is_err() {
        return;
    }

    loop {
        match slot.cmd_rx.recv() {
            Ok(RecheckCmd::TryFastRecheck) => {
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    try_fast_recheck_once(tcx, &mut index, link_state.as_mut())
                })) {
                    Ok(outcome) => outcome,
                    Err(_) => RecheckOutcome::Fallback { reason: "recheck-panicked" },
                };
                let should_exit = matches!(outcome, RecheckOutcome::Fallback { .. });
                if slot.outcome_tx.send(outcome).is_err() || should_exit {
                    break;
                }
            }
            Ok(RecheckCmd::Shutdown) | Err(_) => {
                break;
            }
        }
    }

    drop(link_state);
    // Reset diagnostics before exiting `create_and_enter_global_ctxt` so
    // `tcx.finish()` does not see stale error state from a prior failed recheck.
    tcx.dcx().jr_reset_for_resident_recheck();
}

struct TrackedFile {
    path: PathBuf,
    file_name: FileName,
    mtime: (u64, u32),
    len: u64,
    src: String,
    fns: Vec<EligibleFn>,
    /// An attempted edit may have replaced retained HIR without validating it.
    /// Reparse this owner even when the user restores the last-good source.
    pending_body: Option<usize>,
}

#[derive(Clone, Debug)]
struct EligibleFn {
    def_id: LocalDefId,
    enclosing_mod: LocalDefId,
    /// `None` for free `fn`, `Some((impl_def_id, opt_trait_def_id))` for `impl` method.
    impl_info: Option<(LocalDefId, Option<DefId>)>,
    /// Byte range of the full item/method (`pub fn foo(...) { ... }`) in `TrackedFile::src`.
    item_lo: usize,
    item_hi: usize,
    /// Byte range of the `{ ... }` body block in `TrackedFile::src`.
    body_lo: usize,
    body_hi: usize,
}

struct CrateBodyIndex {
    files: Vec<TrackedFile>,
    rmeta_paths: Vec<PathBuf>,
}

fn file_mtime_len(path: &Path) -> Option<((u64, u32), u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    Some((mtime, meta.len()))
}

fn touch_file_now(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

impl CrateBodyIndex {
    fn build(tcx: TyCtxt<'_>) -> Self {
        let sm = tcx.sess.source_map();
        let mut files = Vec::new();
        let mut file_ranges: Vec<(rustc_span::BytePos, rustc_span::BytePos, usize)> = Vec::new();

        for sf in sm.files().iter() {
            if sf.cnum != LOCAL_CRATE {
                continue;
            }
            let FileName::Real(real) = &sf.name else {
                continue;
            };
            let Some(local_path) = real.local_path() else {
                continue;
            };
            let Some(src) = sf.src.as_ref() else {
                continue;
            };
            let Some((mtime, len)) = file_mtime_len(local_path) else {
                continue;
            };
            let idx = files.len();
            file_ranges.push((sf.start_pos, sf.end_position(), idx));
            files.push(TrackedFile {
                path: local_path.to_path_buf(),
                file_name: sf.name.clone(),
                mtime,
                len,
                src: (**src).clone(),
                fns: Vec::new(),
                pending_body: None,
            });
        }

        // Index all body-eligible local functions whose bodies do not affect `.rmeta`.
        for def_id in tcx.hir_crate_items(()).definitions() {
            let def_kind = tcx.def_kind(def_id);
            let impl_info = match def_kind {
                DefKind::Fn => None,
                DefKind::AssocFn => {
                    let parent = tcx.local_parent(def_id);
                    let DefKind::Impl { of_trait } = tcx.def_kind(parent) else {
                        continue;
                    };
                    if tcx.generics_of(parent).count() != 0 {
                        continue;
                    }
                    let trait_id = if of_trait {
                        tcx.impl_opt_trait_ref(parent).map(|tr| tr.skip_binder().def_id)
                    } else {
                        None
                    };
                    Some((parent, trait_id))
                }
                _ => continue,
            };

            // Only functions whose body cannot change `.rmeta` metadata:
            // non-generic, non-const, non-#[inline], non-async, no RPIT.
            if tcx.generics_of(def_id).count() != 0 {
                continue;
            }
            if tcx.is_const_fn(def_id.to_def_id()) {
                continue;
            }
            if format!("{:?}", tcx.codegen_fn_attrs(def_id).inline) != "None" {
                continue;
            }
            if tcx.asyncness(def_id.to_def_id()).is_async() {
                continue;
            }

            let hir_node = tcx.hir_node_by_def_id(def_id);
            let (item_span, body_id, decl) = match hir_node {
                hir::Node::Item(item) => {
                    let hir::ItemKind::Fn { sig, body, .. } = item.kind else {
                        continue;
                    };
                    (item.span, body, sig.decl)
                }
                hir::Node::ImplItem(item) => {
                    let hir::ImplItemKind::Fn(sig, body) = item.kind else {
                        continue;
                    };
                    (item.span, body, sig.decl)
                }
                _ => continue,
            };

            // Skip functions with `impl Trait` return types (RPIT affects signature inference).
            if let hir::FnRetTy::Return(ret_ty) = decl.output {
                if matches!(ret_ty.kind, hir::TyKind::OpaqueDef(..)) {
                    continue;
                }
            }

            let body = tcx.hir_body(body_id);
            let body_span = body.value.span;
            if item_span.from_expansion() || body_span.from_expansion() {
                continue;
            }

            // Locate enclosing TrackedFile by BytePos range.
            let Some(&(start_pos, _end_pos, file_idx)) = file_ranges
                .iter()
                .find(|&&(lo, hi, _)| item_span.lo() >= lo && item_span.hi() <= hi)
            else {
                continue;
            };
            if body_span.lo() < item_span.lo() || body_span.hi() > item_span.hi() {
                continue;
            }

            let item_lo = (item_span.lo() - start_pos).to_usize();
            let item_hi = (item_span.hi() - start_pos).to_usize();
            let body_lo = (body_span.lo() - start_pos).to_usize();
            let body_hi = (body_span.hi() - start_pos).to_usize();
            let bytes = files[file_idx].src.as_bytes();
            if item_hi > bytes.len()
                || body_lo >= body_hi
                || body_hi > item_hi
                || bytes[body_lo] != b'{'
                || bytes[body_hi - 1] != b'}'
            {
                continue;
            }

            let enclosing_mod = tcx.parent_module_from_def_id(def_id).to_local_def_id();
            files[file_idx].fns.push(EligibleFn {
                def_id,
                enclosing_mod,
                impl_info,
                item_lo,
                item_hi,
                body_lo,
                body_hi,
            });
        }

        for file in &mut files {
            file.fns.sort_by_key(|f| f.item_lo);
        }

        let mut rmeta_paths = Vec::new();
        let outputs = tcx.output_filenames(());
        if let rustc_session::config::OutFileName::Real(path) =
            outputs.path(rustc_session::config::OutputType::Metadata)
        {
            rmeta_paths.push(path);
        }

        CrateBodyIndex { files, rmeta_paths }
    }
}

/// Returns true iff `old` and `new` have the exact same stream of non-trivia
/// Rust tokens (ignoring whitespace and non-doc comments; preserving doc comments).
fn tokens_semantically_equal(old: &str, new: &str) -> bool {
    fn next_semantic<'a>(
        src: &'a str,
        pos: &mut usize,
        iter: &mut impl Iterator<Item = rustc_lexer::Token>,
    ) -> Option<(TokenKind, &'a str)> {
        for tok in iter {
            let start = *pos;
            let end = start + tok.len as usize;
            *pos = end;
            match tok.kind {
                TokenKind::Whitespace
                | TokenKind::LineComment { doc_style: None }
                | TokenKind::BlockComment { doc_style: None, terminated: true } => continue,
                kind => return Some((kind, &src[start..end])),
            }
        }
        None
    }

    let mut old_iter = rustc_lexer::tokenize(old, FrontmatterAllowed::No);
    let mut new_iter = rustc_lexer::tokenize(new, FrontmatterAllowed::No);
    let (mut old_pos, mut new_pos) = (0usize, 0usize);
    loop {
        match (
            next_semantic(old, &mut old_pos, &mut old_iter),
            next_semantic(new, &mut new_pos, &mut new_iter),
        ) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => continue,
            _ => return false,
        }
    }
}

/// Computes the minimal changed byte range `[prefix, old_end)` in `old` and
/// `[prefix, new_end)` in `new`.
fn minimal_diff_range(old: &str, new: &str) -> (usize, usize, usize) {
    let ob = old.as_bytes();
    let nb = new.as_bytes();
    let min_len = ob.len().min(nb.len());
    let mut prefix = 0;
    while prefix < min_len && ob[prefix] == nb[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix && ob[ob.len() - 1 - suffix] == nb[nb.len() - 1 - suffix] {
        suffix += 1;
    }
    (prefix, ob.len() - suffix, nb.len() - suffix)
}

/// Shifts (or drops if overlapping a signature) `EligibleFn` byte offsets when
/// a whitespace/comment edit changes file length by `delta`.
fn shift_fns_for_trivia_edit(
    fns: &mut Vec<EligibleFn>,
    diff_lo: usize,
    old_diff_hi: usize,
    delta: isize,
) {
    if delta == 0 {
        return;
    }
    fns.retain_mut(|f| {
        if old_diff_hi <= f.item_lo {
            f.item_lo = (f.item_lo as isize + delta) as usize;
            f.item_hi = (f.item_hi as isize + delta) as usize;
            f.body_lo = (f.body_lo as isize + delta) as usize;
            f.body_hi = (f.body_hi as isize + delta) as usize;
            true
        } else if diff_lo >= f.item_hi {
            true
        } else if diff_lo > f.body_lo && old_diff_hi < f.body_hi {
            f.item_hi = (f.item_hi as isize + delta) as usize;
            f.body_hi = (f.body_hi as isize + delta) as usize;
            true
        } else {
            // Trivia edit overlapped signature/braces; drop this fn from index
            // so future edits inside it safely fall back to full compile.
            false
        }
    });
}

struct PendingFileEdit {
    file_idx: usize,
    mtime: (u64, u32),
    len: u64,
    new_src: String,
    diff_lo: usize,
    old_diff_hi: usize,
    delta: isize,
    /// `None` if comment/whitespace-only; `Some((fn_idx, new_item_hi, new_body_hi, delta))` if code edit.
    fn_edit: Option<(usize, usize, usize, isize)>,
}

fn try_fast_recheck_once<'tcx>(
    tcx: TyCtxt<'tcx>,
    index: &mut CrateBodyIndex,
    mut link_state: Option<&mut ParkedLinkState<'_>>,
) -> RecheckOutcome {
    tcx.dcx().jr_reset_for_resident_recheck();
    let classify_cost = rustc_query_impl::provider_stats::phase("resident_body::classify");

    // 1. Stat all tracked local source files and classify edits.
    let mut edits: Vec<PendingFileEdit> = Vec::new();
    for (file_idx, file) in index.files.iter().enumerate() {
        let Some((mtime, len)) = file_mtime_len(&file.path) else {
            return RecheckOutcome::Fallback { reason: "source-file-deleted" };
        };
        if mtime == file.mtime && len == file.len && file.pending_body.is_none() {
            continue;
        }
        let Ok(new_src) = fs::read_to_string(&file.path) else {
            return RecheckOutcome::Fallback { reason: "source-file-unreadable" };
        };
        if new_src == file.src {
            edits.push(PendingFileEdit {
                file_idx,
                mtime,
                len,
                new_src,
                diff_lo: 0,
                old_diff_hi: 0,
                delta: 0,
                fn_edit: file.pending_body.map(|fn_idx| {
                    let f = &file.fns[fn_idx];
                    (fn_idx, f.item_hi, f.body_hi, 0)
                }),
            });
            continue;
        }
        let (diff_lo, old_diff_hi, _new_diff_hi) = minimal_diff_range(&file.src, &new_src);
        let delta = new_src.len() as isize - file.src.len() as isize;
        if tokens_semantically_equal(&file.src, &new_src) {
            if file.pending_body.is_some() {
                return RecheckOutcome::Fallback { reason: "recovery-with-trivia-edit" };
            }
            edits.push(PendingFileEdit {
                file_idx,
                mtime,
                len,
                new_src,
                diff_lo,
                old_diff_hi,
                delta,
                fn_edit: None,
            });
            continue;
        }

        // Verify minimal byte diff lies strictly inside a single eligible
        // function's `{ ... }` body.
        let Some((fn_idx, f)) = file.fns.iter().enumerate().find(|(_, f)| {
            diff_lo > f.body_lo && old_diff_hi < f.body_hi
        }) else {
            return RecheckOutcome::Fallback { reason: "non-body-edit" };
        };

        if file.pending_body.is_some_and(|pending| pending != fn_idx) {
            return RecheckOutcome::Fallback { reason: "recovery-owner-changed" };
        }
        let new_item_hi = (f.item_hi as isize + delta) as usize;
        let new_body_hi = (f.body_hi as isize + delta) as usize;
        if new_item_hi > new_src.len()
            || new_body_hi > new_item_hi
            || !new_src.is_char_boundary(f.item_lo)
            || !new_src.is_char_boundary(new_item_hi)
            || new_src.as_bytes()[f.body_lo] != b'{'
            || new_src.as_bytes()[new_body_hi - 1] != b'}'
        {
            return RecheckOutcome::Fallback { reason: "body-bounds-invalid" };
        }

        edits.push(PendingFileEdit {
            file_idx,
            mtime,
            len,
            new_src,
            diff_lo,
            old_diff_hi,
            delta,
            fn_edit: Some((fn_idx, new_item_hi, new_body_hi, delta)),
        });
    }

    // 2. Fast exit if 0 semantic changes across all files.
    let has_code_edit = edits.iter().any(|e| e.fn_edit.is_some());
    if !has_code_edit {
        let reason = if edits.is_empty() { "unchanged" } else { "whitespace-or-comment" };
        for edit in edits {
            let file = &mut index.files[edit.file_idx];
            shift_fns_for_trivia_edit(&mut file.fns, edit.diff_lo, edit.old_diff_hi, edit.delta);
            file.mtime = edit.mtime;
            file.len = edit.len;
            file.src = edit.new_src;
        }
        for path in &index.rmeta_paths {
            touch_file_now(path);
        }
        return RecheckOutcome::Done { status: 0, reason };
    }

    drop(classify_cost);
    let check_cost = rustc_query_impl::provider_stats::phase("resident_body::check");
    // 3. Re-parse, re-resolve, re-lower, and re-check each edited function body.
    for edit in &edits {
        let Some((fn_idx, _new_item_hi, new_body_hi, _delta)) = edit.fn_edit else {
            continue;
        };
        index.files[edit.file_idx].pending_body = Some(fn_idx);
        let file = &index.files[edit.file_idx];
        let f = &file.fns[fn_idx];
        let fn_slice = &edit.new_src[f.item_lo..new_body_hi];

        // Pad with exact prefix newlines & spaces so line/column numbers in
        // diagnostics match the edited source file 100%.
        let prefix_str = &edit.new_src[..f.item_lo];
        let prefix_lines = prefix_str.bytes().filter(|&b| b == b'\n').count();
        let prefix_cols = match prefix_str.rfind('\n') {
            Some(nl) => prefix_str.len() - nl - 1,
            None => prefix_str.len(),
        };
        let mut padded = String::with_capacity(prefix_lines + prefix_cols + fn_slice.len());
        for _ in 0..prefix_lines {
            padded.push('\n');
        }
        for _ in 0..prefix_cols {
            padded.push(' ');
        }
        padded.push_str(fn_slice);

        static RECHECK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = RECHECK_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = rustc_span::FileName::Custom(format!(
            "{} (resident #{seq})",
            file.file_name.prefer_local_unconditionally()
        ));
        let mut parser = match rustc_parse::new_parser_from_source_str(
            &tcx.sess.psess,
            file_name,
            padded,
            StripTokens::Nothing,
        ) {
            Ok(p) => p,
            Err(errs) => {
                for err in errs {
                    err.emit();
                }
                tcx.dcx().emit_stashed_diagnostics();
                tcx.dcx().print_error_count();
                return RecheckOutcome::Done { status: 1, reason: "body-lex-error" };
            }
        };

        let mut ast_owner = if f.impl_info.is_some() {
            match parser.jr_parse_impl_assoc_item() {
                Ok(Some(assoc)) => AstOwner::ImplItem(assoc),
                Ok(None) => return RecheckOutcome::Fallback { reason: "parse-empty-assoc" },
                Err(err) => {
                    err.emit();
                    tcx.dcx().emit_stashed_diagnostics();
                    tcx.dcx().print_error_count();
                    return RecheckOutcome::Done { status: 1, reason: "body-parse-error" };
                }
            }
        } else {
            match parser.parse_item(ForceCollect::No, AllowConstBlockItems::Yes) {
                Ok(Some(item)) => AstOwner::Item(item),
                Ok(None) => return RecheckOutcome::Fallback { reason: "parse-empty-item" },
                Err(err) => {
                    err.emit();
                    tcx.dcx().emit_stashed_diagnostics();
                    tcx.dcx().print_error_count();
                    return RecheckOutcome::Done { status: 1, reason: "body-parse-error" };
                }
            }
        };

        // Ensure the edit didn't leave unbalanced braces / trailing tokens.
        if parser.token != rustc_ast::token::TokenKind::Eof {
            return RecheckOutcome::Fallback { reason: "trailing-tokens-after-fn" };
        }
        if tcx.dcx().has_errors().is_some() {
            tcx.dcx().emit_stashed_diagnostics();
            tcx.dcx().print_error_count();
            return RecheckOutcome::Done { status: 1, reason: "body-parse-error" };
        }

        // Late-resolve the re-parsed function using the retained Resolver.
        let resolve_res = passes::jr_with_retained_resolver(|resolver| {
            resolver.jr_resolve_single_fn(f.def_id, f.enclosing_mod, f.impl_info, &mut ast_owner)
        });
        let ast_lowering = match resolve_res {
            Some(Ok(lowering)) => lowering,
            Some(Err(reason)) => return RecheckOutcome::Fallback { reason },
            None => return RecheckOutcome::Fallback { reason: "no-retained-resolver" },
        };

        if tcx.dcx().has_errors().is_some() {
            tcx.dcx().emit_stashed_diagnostics();
            tcx.dcx().print_error_count();
            return RecheckOutcome::Done { status: 1, reason: "body-resolve-error" };
        }

        // Lower ONLY this single owner to HIR and swap it into TyCtxt's query caches.
        // Temporarily unfreeze `definitions` so elided lifetimes in signatures (e.g. `&str`)
        // can allocate their synthetic `LifetimeParam` defs without panicking, then re-freeze.
        // Suppress incremental `DepGraph` recording so re-forced queries do not collide
        // with already-allocated `DepNode`s from the initial warm-incremental check.
        // SAFETY: We hold exclusive single-threaded access to the parked `TyCtxt`.
        rustc_middle::dep_graph::jr_with_dep_graph_suppressed(|| {
            let new_owner = tcx.dep_graph.with_ignore(|| {
                unsafe {
                    tcx.untracked().definitions.jr_unfreeze();
                }
                let owner = passes::jr_lower_single_owner(tcx, &ast_lowering, &ast_owner);
                tcx.untracked().definitions.freeze();
                owner
            });
            // SAFETY: We hold exclusive single-threaded access to the parked `TyCtxt`.
            unsafe {
                tcx.jr_replace_body_and_evict(f.def_id, new_owner);
            }

            // Run real `typeck` + `mir_borrowck` (which also runs THIR, MIR build,
            // unsafety check, match exhaustiveness, liveness, and drop elaboration).
            tcx.dep_graph.with_ignore(|| {
                let _ = tcx.typeck(f.def_id);
                if tcx.dcx().has_errors().is_none() {
                    let _ = tcx.mir_borrowck(f.def_id);
                    let _ = tcx.check_liveness(f.def_id);
                }
                tcx.dcx().emit_stashed_diagnostics();
            });
        });

        if tcx.dcx().has_errors().is_some() {
            tcx.dcx().print_error_count();
            return RecheckOutcome::Done { status: 1, reason: "body-check-error" };
        }
    }

    drop(check_cost);
    // 4. Refresh link-time reachability and re-codegen every affected CGU.
    // New closure DefIds can change generic instantiations in other CGUs too.
    // Keep suppression active through codegen and linking: the initial compile
    // already persisted its dep graph, so repeated task nodes cannot be recorded.
    let mut relinked = false;
    let relink_result = rustc_middle::dep_graph::jr_with_dep_graph_suppressed(|| {
        if let Some(ref mut ls) = link_state {
            let graph_cost = rustc_query_impl::provider_stats::phase("resident_body::mono_graph");
            let edited: Vec<_> = edits
                .iter()
                .filter_map(|edit| {
                    edit.fn_edit.map(|(fn_idx, _, _, _)| {
                        index.files[edit.file_idx].fns[fn_idx].def_id
                    })
                })
                .collect();
            let old_cgus = tcx.collect_and_partition_mono_items(()).codegen_units;
            // SAFETY: The parked context is exclusively owned on this thread,
            // with incremental recording suppressed for the entire operation.
            let partitions = unsafe { tcx.jr_refresh_mono_partitions(&edited) };
            let fresh_cgus = partitions.codegen_units;
            // JoinedLinker currently retains a fixed module set. A changed set
            // must fail open before writing any of those object files.
            if old_cgus.len() != fresh_cgus.len()
                || fresh_cgus.iter().any(|fresh| {
                    !old_cgus.iter().any(|old| old.name() == fresh.name())
                })
            {
                return Some(RecheckOutcome::Fallback { reason: "cgu-set-changed" });
            }
            let mut dirty_cgus = Vec::new();
            ls.cgu_map.clear();
            for fresh in fresh_cgus {
                let old = old_cgus.iter().find(|old| old.name() == fresh.name()).unwrap();
                // `size_estimate` only steers partitioning, which the name
                // comparison above already pinned. It never changes the
                // object a CGU compiles to, so a body edit that grows one
                // function must not dirty every CGU that holds a copy of it.
                let same = |a: &rustc_middle::mono::MonoItemData,
                            b: &rustc_middle::mono::MonoItemData| {
                    a.inlined == b.inlined
                        && a.linkage == b.linkage
                        && a.visibility == b.visibility
                };
                let graph_changed = old.items().len() != fresh.items().len()
                    || fresh
                        .items()
                        .iter()
                        .any(|(item, data)| old.items().get(item).is_none_or(|o| !same(o, data)));
                if graph_changed {
                    drop(rustc_query_impl::provider_stats::phase("resident_body::dirty_graph"));
                }
                let mut body_changed = false;
                for (item, _) in fresh.items() {
                    if let rustc_middle::mono::MonoItem::Fn(instance) = item
                        && let Some(id) = instance.def_id().as_local()
                    {
                        body_changed |= edited.contains(&id);
                        if instance.args.is_empty() {
                            ls.cgu_map.insert(id, fresh.name());
                        }
                    }
                }
                if body_changed {
                    drop(rustc_query_impl::provider_stats::phase("resident_body::dirty_body"));
                }
                if graph_changed || body_changed {
                    dirty_cgus.push(fresh.name());
                }
            }
            drop(graph_cost);
            for cgu_name in dirty_cgus {
                let _codegen_cost =
                    rustc_query_impl::provider_stats::phase("resident_body::codegen_unit");
                let Some(compiled) = ls.codegen_backend.jr_recompile_single_cgu(tcx, cgu_name)
                else {
                    return Some(RecheckOutcome::Fallback { reason: "cgu-recompile-unsupported" });
                };
                if !ls.joined.jr_replace_module(cgu_name.as_str(), compiled) {
                    return Some(RecheckOutcome::Fallback { reason: "cgu-not-found-in-modules" });
                }
            }
            let link_cost = rustc_query_impl::provider_stats::phase("resident_body::link");
            ls.joined.jr_relink(tcx.sess, ls.codegen_backend);
            drop(link_cost);
            if tcx.dcx().has_errors().is_some() {
                tcx.dcx().print_error_count();
                return Some(RecheckOutcome::Done { status: 1, reason: "body-relink-error" });
            }
            relinked = true;
        }
        None
    });
    if let Some(outcome) = relink_result {
        return outcome;
    }

    // 5. All edited functions checked cleanly! Update our baseline index & touch `.rmeta`.
    for edit in edits {
        let file = &mut index.files[edit.file_idx];
        if let Some((fn_idx, new_item_hi, new_body_hi, delta)) = edit.fn_edit {
            file.fns[fn_idx].item_hi = new_item_hi;
            file.fns[fn_idx].body_hi = new_body_hi;
            for later in &mut file.fns[fn_idx + 1..] {
                later.item_lo = (later.item_lo as isize + delta) as usize;
                later.item_hi = (later.item_hi as isize + delta) as usize;
                later.body_lo = (later.body_lo as isize + delta) as usize;
                later.body_hi = (later.body_hi as isize + delta) as usize;
            }
        } else {
            shift_fns_for_trivia_edit(&mut file.fns, edit.diff_lo, edit.old_diff_hi, edit.delta);
        }
        file.mtime = edit.mtime;
        file.len = edit.len;
        file.src = edit.new_src;
        file.pending_body = None;
    }
    for path in &index.rmeta_paths {
        touch_file_now(path);
    }

    RecheckOutcome::Done {
        status: 0,
        reason: if relinked { "body-relink-ok" } else { "body-recheck-ok" },
    }
}
