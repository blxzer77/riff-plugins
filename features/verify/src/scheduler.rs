//! Incremental `when_changed` probe selection, on-demand service startup
//! scoping, and bounded 2-phase parallel probe scheduling (`std::thread::scope`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use riff_core::workspace::glob_matches;

use crate::harness::{
    ProbeSpec, ProbeTier, VerifyManifest, extract_placeholder_vars, extract_profile_vars,
};

/// Manifest/contract paths whose modification always forces a full suite run.
const FULL_TRIGGER_PATHS: &[&str] = &[
    ".riff/verify.toml",
    ".riff/contract.toml",
    ".riff/task-contract.toml",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionMode {
    Full { reason: String },
    Incremental,
    TierFast,
    SingleProbe { probe_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedUnaffected {
    pub id: String,
    pub kind: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionPlan {
    pub mode: ExecutionMode,
    /// Manifest indices of selected probes, in manifest declaration order.
    pub selected_indices: Vec<usize>,
    /// Phase 1 (`StaticParallel`): topological waves of stateless probe indices.
    /// Probes inside one wave can execute concurrently (bounded by `max_parallel`);
    /// wave `k + 1` starts only after wave `k` completes.
    pub phase1_waves: Vec<Vec<usize>>,
    /// Phase 2 (`ServiceOrdered`): service-bound / stateful / sequential probe
    /// indices in valid topological declaration order (preserved for backward
    /// compatibility).
    pub phase2_ordered: Vec<usize>,
    /// Phase 2 disjoint service-group topological waves. Probes within one wave
    /// target strictly disjoint service groups (or are explicitly `parallel = true`
    /// without overlapping services) and contain no exclusive/mutating barriers;
    /// exclusive probes (`RestartService`, `Mutation`, `heavy = true`,
    /// `parallel = false`, mutating requests, or unattributed shared-service
    /// probes) always execute alone in single-element barrier waves.
    pub phase2_waves: Vec<Vec<usize>>,
    /// Unselected probes skipped as unaffected in incremental mode (in manifest order).
    pub skipped: Vec<SkippedUnaffected>,
    /// Service names (in manifest declaration order) required by selected probes.
    pub required_services: Vec<String>,
}

impl ExecutionPlan {
    /// Returns `true` when incremental or fast-tier selection actually skipped
    /// at least one probe.
    pub fn is_incremental(&self) -> bool {
        matches!(
            self.mode,
            ExecutionMode::Incremental | ExecutionMode::TierFast
        ) && !self.skipped.is_empty()
    }
}

/// Computes a deterministic execution plan from a manifest, workspace changed
/// paths, optional `--probe` filter, and `--full` flag.
pub fn select_plan(
    manifest: &VerifyManifest,
    changed_paths: &[String],
    probe_filter: Option<&str>,
    force_full: bool,
) -> ExecutionPlan {
    select_plan_with_skipped(
        manifest,
        changed_paths,
        probe_filter,
        force_full,
        &BTreeSet::new(),
    )
}

/// Computes a deterministic execution plan while excluding `skipped_services`
/// (e.g. local app services bypassed by `skip_if_env_set = "RIFF_TARGET_URL"`)
/// BEFORE computing transitive `auto_port_var` service dependencies.
pub fn select_plan_with_skipped(
    manifest: &VerifyManifest,
    changed_paths: &[String],
    probe_filter: Option<&str>,
    force_full: bool,
    skipped_services: &BTreeSet<String>,
) -> ExecutionPlan {
    select_plan_with_options(
        manifest,
        changed_paths,
        probe_filter,
        force_full,
        None,
        skipped_services,
    )
}

/// Computes a deterministic execution plan honoring explicit `tier_override`
/// (`--tier fast` / `--tier full`), `--probe`, `--full`, incremental
/// `when_changed` matching, and `skipped_services`.
pub fn select_plan_with_options(
    manifest: &VerifyManifest,
    changed_paths: &[String],
    probe_filter: Option<&str>,
    force_full: bool,
    tier_override: Option<ProbeTier>,
    skipped_services: &BTreeSet<String>,
) -> ExecutionPlan {
    let normalized_changed: Vec<String> = changed_paths.iter().map(|p| normalize_rel(p)).collect();

    let env_direct = build_env_direct_refs(&manifest.env);
    let port_var_to_service: BTreeMap<String, String> = manifest
        .services
        .iter()
        .filter_map(|svc| {
            svc.auto_port_var
                .as_ref()
                .map(|var| (var.clone(), svc.name.clone()))
        })
        .collect();

    let service_transitive_vars: BTreeMap<&str, BTreeSet<String>> = manifest
        .services
        .iter()
        .map(|svc| {
            let direct = svc.referenced_env_vars();
            (svc.name.as_str(), expand_env_vars(&direct, &env_direct))
        })
        .collect();

    let profile_vars_map: BTreeMap<&str, BTreeSet<String>> = manifest
        .browser_profiles
        .iter()
        .map(|prof| {
            let mut vars = BTreeSet::new();
            extract_profile_vars(prof, &mut vars);
            (prof.name.as_str(), vars)
        })
        .collect();

    let probe_transitive_vars: Vec<BTreeSet<String>> = manifest
        .probes
        .iter()
        .map(|probe| {
            let mut direct = probe.referenced_env_vars();
            if let Some(prof_name) = probe.browser_profile_name()
                && let Some(pvars) = profile_vars_map.get(prof_name)
            {
                direct.extend(pvars.iter().cloned());
            }
            expand_env_vars(&direct, &env_direct)
        })
        .collect();

    let probe_port_services: Vec<BTreeSet<String>> = probe_transitive_vars
        .iter()
        .map(|vars| {
            port_var_to_service
                .iter()
                .filter(|(port_var, _)| vars.contains(*port_var))
                .map(|(_, svc_name)| svc_name.clone())
                .collect()
        })
        .collect();

    let probe_direct_services: Vec<BTreeSet<String>> = manifest
        .probes
        .iter()
        .enumerate()
        .map(|(i, probe)| {
            let mut svcs = probe_port_services[i].clone();
            for s in probe.uses_services() {
                svcs.insert(s.clone());
            }
            if let ProbeSpec::RestartService { service, .. } = probe {
                svcs.insert(service.clone());
            }
            svcs
        })
        .collect();

    let service_when_changed_matches: BTreeMap<&str, Option<bool>> = manifest
        .services
        .iter()
        .map(|svc| {
            let m = if svc.when_changed.is_empty() {
                None
            } else {
                Some(any_glob_matches(&svc.when_changed, &normalized_changed))
            };
            (svc.name.as_str(), m)
        })
        .collect();

    let id_to_idx: BTreeMap<&str, usize> = manifest
        .probes
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id(), i))
        .collect();

    // 1. Determine execution mode & selected/skipped probe sets.
    let (mode, selected_indices, skipped) = if let Some(only_id) = probe_filter {
        let selected: Vec<usize> = id_to_idx.get(only_id).copied().into_iter().collect();
        (
            ExecutionMode::SingleProbe {
                probe_id: only_id.to_string(),
            },
            selected,
            Vec::new(),
        )
    } else if force_full || tier_override == Some(ProbeTier::Full) {
        (
            ExecutionMode::Full {
                reason: if tier_override == Some(ProbeTier::Full) {
                    "requested --tier full".into()
                } else {
                    "forced full run".into()
                },
            },
            (0..manifest.probes.len()).collect(),
            Vec::new(),
        )
    } else if tier_override == Some(ProbeTier::Fast) {
        let mut selected_set = BTreeSet::new();
        for (i, probe) in manifest.probes.iter().enumerate() {
            if probe.tier() == ProbeTier::Fast {
                selected_set.insert(i);
            }
        }
        // Propagate `depends_on` transitively so fast probes never run without prerequisites.
        let mut queue: VecDeque<usize> = selected_set.iter().copied().collect();
        while let Some(u) = queue.pop_front() {
            for dep in manifest.probes[u].depends_on() {
                if let Some(&dep_idx) = id_to_idx.get(dep.as_str())
                    && selected_set.insert(dep_idx)
                {
                    queue.push_back(dep_idx);
                }
            }
        }
        let mut selected = Vec::with_capacity(selected_set.len());
        let mut skipped = Vec::new();
        for (i, probe) in manifest.probes.iter().enumerate() {
            if selected_set.contains(&i) {
                selected.push(i);
            } else {
                skipped.push(SkippedUnaffected {
                    id: probe.id().to_string(),
                    kind: probe.kind_name().to_string(),
                    reason: "tier=full (skipped by --tier fast; run with --tier full or --full)"
                        .into(),
                });
            }
        }
        (ExecutionMode::TierFast, selected, skipped)
    } else if normalized_changed.is_empty() {
        (
            ExecutionMode::Full {
                reason: "no changed paths detected".into(),
            },
            (0..manifest.probes.len()).collect(),
            Vec::new(),
        )
    } else if let Some(trigger_path) = normalized_changed
        .iter()
        .find(|p| FULL_TRIGGER_PATHS.contains(&p.as_str()))
    {
        (
            ExecutionMode::Full {
                reason: format!("verification config `{trigger_path}` changed"),
            },
            (0..manifest.probes.len()).collect(),
            Vec::new(),
        )
    } else {
        let mut selected_set = BTreeSet::new();
        let mut skip_reasons: BTreeMap<usize, String> = BTreeMap::new();

        for (i, probe) in manifest.probes.iter().enumerate() {
            if probe.always_run() == Some(true) {
                selected_set.insert(i);
                continue;
            }
            if probe.tier() == ProbeTier::Full {
                skip_reasons.insert(
                    i,
                    "tier=full (skipped in incremental run; pass --full to run)".into(),
                );
                continue;
            }
            if !probe.when_changed().is_empty() {
                let probe_matched = any_glob_matches(probe.when_changed(), &normalized_changed);
                let routes_file_matched = match probe {
                    ProbeSpec::BrowserSweep {
                        routes_file: Some(rf),
                        ..
                    } => routes_file_changed(rf, &manifest.env, &normalized_changed),
                    _ => false,
                };
                let svc_matched = probe_direct_services[i]
                    .iter()
                    .any(|s| service_when_changed_matches.get(s.as_str()) == Some(&Some(true)));
                if probe_matched || routes_file_matched || svc_matched {
                    selected_set.insert(i);
                } else {
                    skip_reasons.insert(i, "unaffected by changed paths".into());
                }
            } else {
                // Backward-compatible default: unannotated probes always run,
                // unless every explicitly associated service defines `when_changed`
                // and none of those services matched (still triggered if an attached
                // `routes_file` itself changed).
                let routes_file_matched = match probe {
                    ProbeSpec::BrowserSweep {
                        routes_file: Some(rf),
                        ..
                    } => routes_file_changed(rf, &manifest.env, &normalized_changed),
                    _ => false,
                };
                let associated = &probe_direct_services[i];
                let all_associated_unaffected = !routes_file_matched
                    && !associated.is_empty()
                    && associated.iter().all(|s| {
                        service_when_changed_matches.get(s.as_str()) == Some(&Some(false))
                    });
                if all_associated_unaffected {
                    skip_reasons.insert(i, "associated service unaffected by changed paths".into());
                } else {
                    selected_set.insert(i);
                }
            }
        }

        // Propagate selection transitively along `depends_on`.
        let mut queue: VecDeque<usize> = selected_set.iter().copied().collect();
        while let Some(u) = queue.pop_front() {
            for dep in manifest.probes[u].depends_on() {
                if let Some(&dep_idx) = id_to_idx.get(dep.as_str())
                    && selected_set.insert(dep_idx)
                {
                    queue.push_back(dep_idx);
                }
            }
        }

        let mut selected = Vec::with_capacity(selected_set.len());
        let mut skipped = Vec::new();
        for (i, probe) in manifest.probes.iter().enumerate() {
            if selected_set.contains(&i) {
                selected.push(i);
            } else {
                skipped.push(SkippedUnaffected {
                    id: probe.id().to_string(),
                    kind: probe.kind_name().to_string(),
                    reason: skip_reasons
                        .remove(&i)
                        .unwrap_or_else(|| "unaffected by changed paths".into()),
                });
            }
        }
        (ExecutionMode::Incremental, selected, skipped)
    };

    // 2. Compute on-demand required services for selected probes, excluding
    //    `skipped_services` BEFORE expanding service-to-service dependencies so
    //    helper services (e.g. a local DB only referenced by a skipped app) are
    //    never started needlessly.
    let mut needed_services: BTreeSet<String> = BTreeSet::new();
    let any_service_scoped = manifest.services.iter().any(|s| !s.when_changed.is_empty());

    for &i in &selected_indices {
        let probe = &manifest.probes[i];
        for svc_name in &probe_direct_services[i] {
            if !skipped_services.contains(svc_name) {
                needed_services.insert(svc_name.clone());
            }
        }

        // Conservative fallback for legacy network probes without `uses_services`
        // or `auto_port_var` references (e.g. fixed-port localhost servers).
        if is_network_probe(probe)
            && probe.uses_services().is_empty()
            && probe_port_services[i].is_empty()
            && !manifest.services.is_empty()
        {
            if !any_service_scoped || !matches!(mode, ExecutionMode::Incremental) {
                for svc in &manifest.services {
                    if !skipped_services.contains(&svc.name) {
                        needed_services.insert(svc.name.clone());
                    }
                }
            } else {
                let mut matched_any = false;
                for svc in &manifest.services {
                    if !skipped_services.contains(&svc.name)
                        && service_when_changed_matches.get(svc.name.as_str()) != Some(&Some(false))
                    {
                        needed_services.insert(svc.name.clone());
                        matched_any = true;
                    }
                }
                if !matched_any {
                    for svc in &manifest.services {
                        if !skipped_services.contains(&svc.name) {
                            needed_services.insert(svc.name.clone());
                        }
                    }
                }
            }
        }
    }

    // Propagate service-to-service `auto_port_var` dependencies strictly from
    // non-skipped required services.
    let mut svc_queue: VecDeque<String> = needed_services.iter().cloned().collect();
    while let Some(svc_name) = svc_queue.pop_front() {
        if let Some(vars) = service_transitive_vars.get(svc_name.as_str()) {
            for (port_var, dep_svc) in &port_var_to_service {
                if !skipped_services.contains(dep_svc)
                    && vars.contains(port_var)
                    && needed_services.insert(dep_svc.clone())
                {
                    svc_queue.push_back(dep_svc.clone());
                }
            }
        }
    }

    // Preserve manifest declaration order for service startup.
    let required_services: Vec<String> = manifest
        .services
        .iter()
        .filter(|svc| needed_services.contains(&svc.name))
        .map(|svc| svc.name.clone())
        .collect();

    // 3. Classify selected probes into Phase 1 (`StaticParallel`) vs Phase 2 (`ServiceOrdered`).
    let selected_set: BTreeSet<usize> = selected_indices.iter().copied().collect();
    let is_service_bound = |idx: usize| -> bool {
        let probe = &manifest.probes[idx];
        matches!(
            probe,
            ProbeSpec::Http { .. }
                | ProbeSpec::Tcp { .. }
                | ProbeSpec::BrowserDom { .. }
                | ProbeSpec::BrowserSweep { .. }
                | ProbeSpec::BrowserFlow { .. }
                | ProbeSpec::RestartService { .. }
        ) || !probe.uses_services().is_empty()
            || !probe_port_services[idx].is_empty()
    };

    let first_service_probe_idx = selected_indices
        .iter()
        .copied()
        .find(|&idx| is_service_bound(idx));

    let any_required_service_uses_scratch = required_services.iter().any(|name| {
        service_transitive_vars
            .get(name.as_str())
            .is_some_and(|vars| vars.contains("RIFF_VERIFY_SCRATCH"))
    });

    let first_scratch_cmd_idx = selected_indices.iter().copied().find(|&idx| {
        matches!(
            manifest.probes[idx],
            ProbeSpec::Command { .. } | ProbeSpec::Mutation { .. }
        ) && probe_transitive_vars[idx].contains("RIFF_VERIFY_SCRATCH")
    });

    let mut phase2_set = BTreeSet::new();
    for &idx in &selected_indices {
        let probe = &manifest.probes[idx];
        let uses_scratch = probe_transitive_vars[idx].contains("RIFF_VERIFY_SCRATCH");

        let must_be_phase2 = is_service_bound(idx)
            || probe.parallel() == Some(false)
            || (!required_services.is_empty()
                && probe.parallel() != Some(true)
                && ((matches!(probe, ProbeSpec::File { .. } | ProbeSpec::Sqlite { .. })
                    && (uses_scratch
                        || first_service_probe_idx.is_some_and(|first| idx > first)))
                    || (matches!(
                        probe,
                        ProbeSpec::Command { .. } | ProbeSpec::Mutation { .. }
                    ) && ((uses_scratch && any_required_service_uses_scratch)
                        || first_service_probe_idx.is_some_and(|first| idx > first)))))
            || (required_services.is_empty()
                && probe.parallel() != Some(true)
                && probe.depends_on().is_empty()
                && matches!(probe, ProbeSpec::File { .. } | ProbeSpec::Sqlite { .. })
                && uses_scratch
                && first_scratch_cmd_idx.is_some_and(|first| idx > first));

        if must_be_phase2 {
            phase2_set.insert(idx);
        }
    }

    // Any selected probe depending on a Phase 2 probe must also run in Phase 2
    // because all Phase 1 waves finish before Phase 2 begins.
    let mut dependents: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &u in &selected_indices {
        for dep in manifest.probes[u].depends_on() {
            if let Some(&v) = id_to_idx.get(dep.as_str())
                && selected_set.contains(&v)
            {
                dependents.entry(v).or_default().push(u);
            }
        }
    }
    let mut p2_queue: VecDeque<usize> = phase2_set.iter().copied().collect();
    while let Some(v) = p2_queue.pop_front() {
        if let Some(children) = dependents.get(&v) {
            for &u in children {
                if phase2_set.insert(u) {
                    p2_queue.push_back(u);
                }
            }
        }
    }

    let phase1_indices: Vec<usize> = selected_indices
        .iter()
        .copied()
        .filter(|idx| !phase2_set.contains(idx))
        .collect();
    let phase2_indices: Vec<usize> = selected_indices
        .iter()
        .copied()
        .filter(|idx| phase2_set.contains(idx))
        .collect();

    let phase1_waves = build_topological_waves(&phase1_indices, &manifest.probes, &id_to_idx);
    let phase2_ordered = build_ordered_sequence(&phase2_indices, &manifest.probes, &id_to_idx);

    // Expand each probe's direct services transitively through service-to-service
    // `auto_port_var` edges so two probes targeting distinct frontends that share
    // an underlying stateful backend service are recognized as overlapping.
    let probe_effective_services: Vec<BTreeSet<String>> = probe_direct_services
        .iter()
        .map(|direct| {
            let mut all = direct.clone();
            let mut queue: VecDeque<String> = direct.iter().cloned().collect();
            while let Some(svc_name) = queue.pop_front() {
                if let Some(vars) = service_transitive_vars.get(svc_name.as_str()) {
                    for (port_var, dep_svc) in &port_var_to_service {
                        if !skipped_services.contains(dep_svc)
                            && vars.contains(port_var)
                            && all.insert(dep_svc.clone())
                        {
                            queue.push_back(dep_svc.clone());
                        }
                    }
                }
            }
            all
        })
        .collect();

    let phase2_waves = build_phase2_waves(
        &phase2_ordered,
        &manifest.probes,
        &id_to_idx,
        &probe_effective_services,
        !required_services.is_empty(),
    );

    ExecutionPlan {
        mode,
        selected_indices,
        phase1_waves,
        phase2_ordered,
        phase2_waves,
        skipped,
        required_services,
    }
}

/// Executes Phase 1 topological waves with bounded concurrency (`1..=4`) using
/// `std::thread::scope` (zero external runtime or thread-pool crates).
pub fn execute_phase1_waves<T, F>(
    waves: &[Vec<usize>],
    max_parallel: usize,
    run_probe: F,
) -> BTreeMap<usize, T>
where
    T: Send,
    F: Fn(usize) -> T + Sync,
{
    execute_waves_bounded(waves, max_parallel, &run_probe, &run_probe)
}

/// Executes Phase 2 disjoint service-group waves with bounded concurrency
/// (`1..=4`) using `std::thread::scope`. Exclusive/mutating probes are always
/// isolated in single-element waves by [`select_plan_with_options`], so wave
/// barriers guarantee strict serialization around them.
pub fn execute_phase2_waves<T, F>(
    waves: &[Vec<usize>],
    max_parallel: usize,
    run_probe: F,
) -> BTreeMap<usize, T>
where
    T: Send,
    F: Fn(usize) -> T + Sync,
{
    execute_waves_bounded(waves, max_parallel, &run_probe, &run_probe)
}

/// Executes Phase 2 waves using `run_exclusive` (with full `&mut` access) for
/// single-element barrier waves or when `max_parallel <= 1`, and fanning out
/// `run_parallel` across bounded scoped threads for multi-probe disjoint waves.
pub fn execute_phase2_waves_with<T, FSeq, FPar>(
    waves: &[Vec<usize>],
    max_parallel: usize,
    run_exclusive: FSeq,
    run_parallel: FPar,
) -> BTreeMap<usize, T>
where
    T: Send,
    FSeq: FnMut(usize) -> T,
    FPar: Fn(usize) -> T + Sync,
{
    execute_waves_bounded(waves, max_parallel, run_exclusive, &run_parallel)
}

fn execute_waves_bounded<T, FSeq, FPar>(
    waves: &[Vec<usize>],
    max_parallel: usize,
    mut run_exclusive: FSeq,
    run_parallel: &FPar,
) -> BTreeMap<usize, T>
where
    T: Send,
    FSeq: FnMut(usize) -> T,
    FPar: Fn(usize) -> T + Sync,
{
    let concurrency = max_parallel.clamp(1, 4);
    let mut out = BTreeMap::new();

    for wave in waves {
        if wave.is_empty() {
            continue;
        }
        if wave.len() == 1 || concurrency == 1 {
            for &idx in wave {
                out.insert(idx, run_exclusive(idx));
            }
            continue;
        }

        let next = AtomicUsize::new(0);
        let collected: Mutex<Vec<(usize, T)>> = Mutex::new(Vec::with_capacity(wave.len()));
        let worker_count = wave.len().min(concurrency);

        std::thread::scope(|scope| {
            let next_ref = &next;
            let collected_ref = &collected;

            for _ in 0..worker_count {
                scope.spawn(move || {
                    loop {
                        let pos = next_ref.fetch_add(1, Ordering::Relaxed);
                        if pos >= wave.len() {
                            break;
                        }
                        let probe_idx = wave[pos];
                        let receipt = run_parallel(probe_idx);
                        collected_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((probe_idx, receipt));
                    }
                });
            }
        });

        for (idx, receipt) in collected.into_inner().unwrap_or_else(|e| e.into_inner()) {
            out.insert(idx, receipt);
        }
    }

    out
}

/// Returns `true` for read-only Phase-2 network/browser probes that may share
/// a wave when explicitly scoped to disjoint non-empty `uses_services`.
fn is_read_only_phase2_probe(probe: &ProbeSpec) -> bool {
    match probe {
        ProbeSpec::Http {
            method,
            body,
            form,
            cookie_jar,
            ..
        } => {
            let method_ro = method.as_deref().is_none_or(|m| {
                matches!(
                    m.trim().to_ascii_uppercase().as_str(),
                    "GET" | "HEAD" | "OPTIONS"
                )
            });
            method_ro && body.is_none() && form.is_empty() && cookie_jar.is_none()
        }
        ProbeSpec::Tcp { .. } => true,
        ProbeSpec::BrowserDom {
            eval_js,
            reload_after_eval,
            post_reload_js,
            ..
        } => eval_js.is_none() && *reload_after_eval != Some(true) && post_reload_js.is_none(),
        ProbeSpec::BrowserSweep { .. } => true,
        ProbeSpec::Command { .. }
        | ProbeSpec::File { .. }
        | ProbeSpec::Sqlite { .. }
        | ProbeSpec::RestartService { .. }
        | ProbeSpec::BrowserFlow { .. }
        | ProbeSpec::Tla { .. }
        | ProbeSpec::Mutation { .. } => false,
    }
}

/// Returns `true` when a Phase-2 probe must NEVER share a wave with any other
/// probe (acts as a strict sequential barrier).
fn is_phase2_exclusive(
    probe: &ProbeSpec,
    effective_services: &BTreeSet<String>,
    has_required_services: bool,
) -> bool {
    if matches!(
        probe,
        ProbeSpec::RestartService { .. } | ProbeSpec::Mutation { .. }
    ) || probe.heavy()
        || probe.parallel() == Some(false)
    {
        return true;
    }

    if probe.parallel() == Some(true) {
        // Even with `parallel = true`, an unattributed network probe when
        // managed services are running conservatively touches shared services.
        if is_network_probe(probe) && effective_services.is_empty() && has_required_services {
            return true;
        }
        return false;
    }

    // Default (`parallel == None`): only read-only network/browser probes with
    // explicit non-empty `uses_services` may share a wave.
    !(is_read_only_phase2_probe(probe) && !probe.uses_services().is_empty())
}

/// Builds topological Phase-2 waves from `phase2_ordered`.
///
/// Safety invariants:
/// 1. Every `depends_on` edge `(v -> u)` places `u` in a strictly later wave
///    than `v`.
/// 2. Exclusive/mutating probes (`RestartService`, `Mutation`, `heavy = true`,
///    `parallel = false`, mutating HTTP/DOM/Flow, or empty-`uses_services`
///    shared-service probes) run alone as sequential barriers preserving
///    `phase2_ordered` declaration order.
/// 3. Within each contiguous segment of parallel-eligible probes between
///    barriers, two probes share a wave only when their effective service sets
///    are strictly disjoint and neither depends on the other.
fn build_phase2_waves(
    phase2_ordered: &[usize],
    probes: &[ProbeSpec],
    id_to_idx: &BTreeMap<&str, usize>,
    effective_services: &[BTreeSet<String>],
    has_required_services: bool,
) -> Vec<Vec<usize>> {
    if phase2_ordered.is_empty() {
        return Vec::new();
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut segment: Vec<usize> = Vec::new();

    let flush_segment = |seg: &mut Vec<usize>, out: &mut Vec<Vec<usize>>| {
        if seg.is_empty() {
            return;
        }
        let mut seg_waves: Vec<Vec<usize>> = Vec::new();
        let mut seg_wave_of: BTreeMap<usize, usize> = BTreeMap::new();

        for &idx in seg.iter() {
            let mut min_wave = 0usize;

            // Constraint 1: strictly after every `depends_on` prerequisite in this segment.
            for dep in probes[idx].depends_on() {
                if let Some(&dep_idx) = id_to_idx.get(dep.as_str())
                    && let Some(&dep_wave) = seg_wave_of.get(&dep_idx)
                {
                    min_wave = min_wave.max(dep_wave + 1);
                }
            }

            // Constraint 2: strictly after any earlier probe in this segment whose
            // effective service footprint overlaps ours (never concurrent on the same service).
            let my_svcs = &effective_services[idx];
            if !my_svcs.is_empty() {
                for (&prev_idx, &prev_wave) in &seg_wave_of {
                    if !my_svcs.is_disjoint(&effective_services[prev_idx]) {
                        min_wave = min_wave.max(prev_wave + 1);
                    }
                }
            }

            if min_wave >= seg_waves.len() {
                seg_waves.resize_with(min_wave + 1, Vec::new);
            }
            seg_waves[min_wave].push(idx);
            seg_wave_of.insert(idx, min_wave);
        }

        out.extend(seg_waves);
        seg.clear();
    };

    for &idx in phase2_ordered {
        let exclusive = is_phase2_exclusive(
            &probes[idx],
            &effective_services[idx],
            has_required_services,
        );
        if exclusive {
            flush_segment(&mut segment, &mut waves);
            waves.push(vec![idx]);
        } else {
            segment.push(idx);
        }
    }
    flush_segment(&mut segment, &mut waves);

    waves
}

fn build_topological_waves(
    indices: &[usize],
    probes: &[ProbeSpec],
    id_to_idx: &BTreeMap<&str, usize>,
) -> Vec<Vec<usize>> {
    if indices.is_empty() {
        return Vec::new();
    }
    let member_set: BTreeSet<usize> = indices.iter().copied().collect();
    let mut in_degree: BTreeMap<usize, usize> = indices.iter().map(|&i| (i, 0)).collect();
    let mut dependents: BTreeMap<usize, Vec<usize>> = BTreeMap::new();

    for &u in indices {
        let mut seen_deps = BTreeSet::new();
        for dep in probes[u].depends_on() {
            if let Some(&v) = id_to_idx.get(dep.as_str())
                && v != u
                && member_set.contains(&v)
                && seen_deps.insert(v)
            {
                *in_degree.entry(u).or_insert(0) += 1;
                dependents.entry(v).or_default().push(u);
            }
        }
    }

    let mut waves = Vec::new();
    let mut visited = BTreeSet::new();
    let mut current: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|i| in_degree.get(i).copied().unwrap_or(0) == 0)
        .collect();

    while !current.is_empty() {
        let mut next = Vec::new();
        for &v in &current {
            visited.insert(v);
            if let Some(children) = dependents.get(&v) {
                for &u in children {
                    if let Some(deg) = in_degree.get_mut(&u) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            next.push(u);
                        }
                    }
                }
            }
        }
        waves.push(current);
        next.sort_unstable();
        current = next;
    }

    // Defensive fallback if called directly on an unvalidated cyclic manifest.
    let remaining: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|i| !visited.contains(i))
        .collect();
    if !remaining.is_empty() {
        waves.push(remaining);
    }
    waves
}

/// Topologically orders Phase 2 probes while preserving exact manifest
/// declaration order whenever no reverse-order `depends_on` edges exist.
fn build_ordered_sequence(
    indices: &[usize],
    probes: &[ProbeSpec],
    id_to_idx: &BTreeMap<&str, usize>,
) -> Vec<usize> {
    if indices.len() <= 1 {
        return indices.to_vec();
    }
    let member_set: BTreeSet<usize> = indices.iter().copied().collect();
    let mut in_degree: BTreeMap<usize, usize> = indices.iter().map(|&i| (i, 0)).collect();
    let mut dependents: BTreeMap<usize, Vec<usize>> = BTreeMap::new();

    for &u in indices {
        let mut seen_deps = BTreeSet::new();
        for dep in probes[u].depends_on() {
            if let Some(&v) = id_to_idx.get(dep.as_str())
                && v != u
                && member_set.contains(&v)
                && seen_deps.insert(v)
            {
                *in_degree.entry(u).or_insert(0) += 1;
                dependents.entry(v).or_default().push(u);
            }
        }
    }

    let mut ready: BTreeSet<usize> = indices
        .iter()
        .copied()
        .filter(|i| in_degree.get(i).copied().unwrap_or(0) == 0)
        .collect();
    let mut ordered = Vec::with_capacity(indices.len());
    let mut visited = BTreeSet::new();

    while let Some(v) = ready.pop_first() {
        visited.insert(v);
        ordered.push(v);
        if let Some(children) = dependents.get(&v) {
            for &u in children {
                if let Some(deg) = in_degree.get_mut(&u) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(u);
                    }
                }
            }
        }
    }

    for &i in indices {
        if !visited.contains(&i) {
            ordered.push(i);
        }
    }
    ordered
}

fn is_network_probe(probe: &ProbeSpec) -> bool {
    matches!(
        probe,
        ProbeSpec::Http { .. }
            | ProbeSpec::Tcp { .. }
            | ProbeSpec::BrowserDom { .. }
            | ProbeSpec::BrowserSweep { .. }
            | ProbeSpec::BrowserFlow { .. }
    )
}

fn normalize_rel(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

/// Checks whether a `browser_sweep` probe's `routes_file` changed.
/// First expands static manifest `[env]` keys (without touching host env);
/// if any `${...}` placeholder remains, converts placeholder spans into `**`
/// globs so custom extensions/directories are matched accurately instead of
/// falling back to hardcoded filename suffixes.
fn routes_file_changed(
    routes_file: &str,
    manifest_env: &BTreeMap<String, String>,
    normalized_changed: &[String],
) -> bool {
    let mut expanded = routes_file.to_string();
    for _ in 0..=manifest_env.len() {
        let next = expand_static_env_only(&expanded, manifest_env);
        if next == expanded {
            break;
        }
        expanded = next;
    }
    let norm_rf = normalize_rel(&expanded);
    if !norm_rf.contains("${") {
        return normalized_changed.iter().any(|p| p == &norm_rf);
    }
    let glob_pat = replace_placeholders_with_glob(&norm_rf);
    normalized_changed
        .iter()
        .any(|p| glob_matches(&glob_pat, p))
}

fn expand_static_env_only(input: &str, env: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let mut depth = 0usize;
            let mut j = i + 1;
            let mut end = None;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(end_idx) = end {
                let expr = &input[i + 2..end_idx];
                if !expr.starts_with("env:")
                    && let Some(val) = env.get(expr)
                {
                    out.push_str(val);
                    i = end_idx + 1;
                    continue;
                }
                out.push_str(&input[i..=end_idx]);
                i = end_idx + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn replace_placeholders_with_glob(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let mut depth = 0usize;
            let mut j = i + 1;
            let mut end = None;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(end_idx) = end {
                out.push_str("**");
                i = end_idx + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn any_glob_matches(patterns: &[String], paths: &[String]) -> bool {
    patterns
        .iter()
        .any(|pat| paths.iter().any(|p| glob_matches(pat, p)))
}

fn build_env_direct_refs(env: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    env.iter()
        .map(|(k, v)| {
            let mut refs = BTreeSet::new();
            extract_placeholder_vars(v, &mut refs);
            (k.clone(), refs)
        })
        .collect()
}

fn expand_env_vars(
    initial: &BTreeSet<String>,
    env_direct: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut all = initial.clone();
    let mut queue: VecDeque<String> = initial.iter().cloned().collect();
    while let Some(key) = queue.pop_front() {
        if let Some(refs) = env_direct.get(&key) {
            for next in refs {
                if all.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::ProbeReceipt;
    use crate::harness::parse_manifest;

    fn sample_incremental_manifest() -> VerifyManifest {
        parse_manifest(
            r#"
version = 1

[[services]]
name = "api"
command = "python3 -m http.server ${API_PORT}"
auto_port_var = "API_PORT"
when_changed = ["backend/**"]

[[services]]
name = "ui"
command = "python3 -m http.server ${UI_PORT}"
auto_port_var = "UI_PORT"
when_changed = ["frontend/**"]

[[probes]]
id = "build-shared"
kind = "command"
cmd = "true"
when_changed = ["shared/**"]

[[probes]]
id = "backend-unit"
kind = "command"
cmd = "true"
when_changed = ["backend/**"]
depends_on = ["build-shared"]

[[probes]]
id = "frontend-lint"
kind = "command"
cmd = "true"
when_changed = ["frontend/**"]

[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/health"
when_changed = ["backend/api/**"]
uses_services = ["api"]

[[probes]]
id = "always-security"
kind = "command"
cmd = "true"
when_changed = ["never-matches/**"]
always_run = true

[[probes]]
id = "legacy-unannotated"
kind = "command"
cmd = "true"

[[probes]]
id = "nightly-soak"
kind = "command"
cmd = "true"
tier = "full"
"#,
        )
        .unwrap()
    }

    #[test]
    fn incremental_selects_matching_probes_propagates_depends_on_and_skips_services() {
        let m = sample_incremental_manifest();
        let changed = vec!["backend/lib.py".to_string()];
        let plan = select_plan(&m, &changed, None, false);

        assert_eq!(plan.mode, ExecutionMode::Incremental);
        assert!(plan.is_incremental());

        let selected_ids: Vec<&str> = plan
            .selected_indices
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        // `backend-unit` matched `backend/**` -> pulled in `build-shared` via `depends_on`!
        // `api-health` matched via `api` service `when_changed = ["backend/**"]`!
        // Wait: let's check a change that does NOT touch `backend/**` next for zero services!
        assert_eq!(
            selected_ids,
            vec![
                "build-shared",
                "backend-unit",
                "api-health",
                "always-security",
                "legacy-unannotated",
            ]
        );
        // Only `api` is required (`ui` is NOT started!).
        assert_eq!(plan.required_services, vec!["api"]);

        let skipped_ids: Vec<&str> = plan.skipped.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(skipped_ids, vec!["frontend-lint", "nightly-soak"]);

        // Phase 1 runs pre-service static commands in topological waves (`build-shared`
        // -> `backend-unit`); unannotated command probes declared after the first service
        // probe (`api-health`) stay in Phase 2 in declaration order unless `parallel = true`.
        let wave_ids: Vec<Vec<&str>> = plan
            .phase1_waves
            .iter()
            .map(|w| w.iter().map(|&i| m.probes[i].id()).collect())
            .collect();
        assert_eq!(wave_ids, vec![vec!["build-shared"], vec!["backend-unit"]]);
        let phase2_ids: Vec<&str> = plan
            .phase2_ordered
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(
            phase2_ids,
            vec!["api-health", "always-security", "legacy-unannotated"]
        );
    }

    #[test]
    fn static_only_change_starts_zero_services() {
        let m = sample_incremental_manifest();
        let changed = vec!["shared/types.rs".to_string()];
        let plan = select_plan(&m, &changed, None, false);

        assert_eq!(plan.mode, ExecutionMode::Incremental);
        assert!(plan.required_services.is_empty());
        assert!(plan.phase2_ordered.is_empty());

        let selected_ids: Vec<&str> = plan
            .selected_indices
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(
            selected_ids,
            vec!["build-shared", "always-security", "legacy-unannotated"]
        );
    }

    #[test]
    fn config_changes_empty_changed_paths_and_force_full_trigger_full_mode() {
        let m = sample_incremental_manifest();

        for trigger in [
            ".riff/verify.toml",
            ".riff/contract.toml",
            ".riff/task-contract.toml",
        ] {
            let plan = select_plan(&m, &[trigger.to_string()], None, false);
            assert!(
                matches!(plan.mode, ExecutionMode::Full { .. }),
                "{trigger} must force full mode"
            );
            assert!(!plan.is_incremental());
            assert_eq!(plan.selected_indices.len(), m.probes.len());
            assert!(plan.skipped.is_empty());
        }

        let empty_plan = select_plan(&m, &[], None, false);
        assert!(matches!(empty_plan.mode, ExecutionMode::Full { .. }));
        assert_eq!(empty_plan.selected_indices.len(), m.probes.len());

        let forced_plan = select_plan(&m, &["shared/types.rs".to_string()], None, true);
        assert!(matches!(forced_plan.mode, ExecutionMode::Full { .. }));
        assert_eq!(forced_plan.selected_indices.len(), m.probes.len());
        assert!(!forced_plan.is_incremental());
    }

    #[test]
    fn conservative_service_fallback_preserves_legacy_fixed_port_manifests() {
        let legacy = parse_manifest(
            r#"
version = 1

[[services]]
name = "web"
command = "python3 server.py"

[[probes]]
id = "lint"
kind = "command"
cmd = "true"
when_changed = ["src/**"]

[[probes]]
id = "check-web"
kind = "http"
url = "http://127.0.0.1:8080/health"
when_changed = ["web/**"]
"#,
        )
        .unwrap();

        // Only `lint` matches -> ZERO services started.
        let static_plan = select_plan(&legacy, &["src/lib.rs".to_string()], None, false);
        assert!(static_plan.required_services.is_empty());

        // `check-web` matches (fixed port, no `uses_services`) -> conservatively starts `web`.
        let web_plan = select_plan(&legacy, &["web/app.py".to_string()], None, false);
        assert_eq!(web_plan.required_services, vec!["web"]);
    }

    #[test]
    fn post_service_sqlite_and_file_probes_stay_in_phase2_preserving_durability_order() {
        let m = parse_manifest(
            r#"
version = 1

[env]
DB_PATH = "${RIFF_VERIFY_SCRATCH}/items.sqlite3"

[[services]]
name = "web"
command = "python3 app.py"
auto_port_var = "APP_PORT"

[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[probes]]
id = "create-item"
kind = "http"
url = "http://127.0.0.1:${APP_PORT}/items"

[[probes]]
id = "restart"
kind = "restart_service"
service = "web"

[[probes]]
id = "check-db"
kind = "sqlite"
db_path = "${DB_PATH}"
sql = "SELECT 1"

[[probes]]
id = "check-file"
kind = "file"
path = "${RIFF_VERIFY_SCRATCH}/export.json"

[[probes]]
id = "tla-check"
kind = "tla"
spec = "specs/A.tla"
config = "specs/A.cfg"
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, false);
        let p1: Vec<&str> = plan
            .phase1_waves
            .iter()
            .flatten()
            .map(|&i| m.probes[i].id())
            .collect();
        let p2: Vec<&str> = plan
            .phase2_ordered
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(p1, vec!["unit", "tla-check"]);
        assert_eq!(p2, vec!["create-item", "restart", "check-db", "check-file"]);
    }

    #[test]
    fn probe_depending_on_phase2_probe_is_promoted_to_phase2() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "api"
command = "true"
auto_port_var = "PORT"

[[probes]]
id = "hit-api"
kind = "http"
url = "http://127.0.0.1:${PORT}/"

[[probes]]
id = "post-cmd"
kind = "command"
cmd = "true"
depends_on = ["hit-api"]
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, false);
        assert!(plan.phase1_waves.is_empty());
        let p2: Vec<&str> = plan
            .phase2_ordered
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(p2, vec!["hit-api", "post-cmd"]);
    }

    #[test]
    fn wb_go_kv_ttl_post_service_command_stays_in_phase2_in_order() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "kv-daemon"
command = "exec \"${RIFF_VERIFY_SCRATCH}/kvserver\" --addr 127.0.0.1:${KV_PORT}"
auto_port_var = "KV_PORT"
ready_url = "http://127.0.0.1:${KV_PORT}/healthz"

[[probes]]
id = "go-race-tests"
kind = "command"
cmd = "go test -race ./..."

[[probes]]
id = "put-permanent"
kind = "http"
method = "PUT"
url = "http://127.0.0.1:${KV_PORT}/kv/perm"

[[probes]]
id = "put-short-ttl"
kind = "http"
method = "PUT"
url = "http://127.0.0.1:${KV_PORT}/kv/temp"

[[probes]]
id = "wait-expiry"
kind = "command"
cmd = "sleep 0.5"

[[probes]]
id = "temp-expired-before-restart"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${KV_PORT}/kv/temp"

[[probes]]
id = "restart-kv"
kind = "restart_service"
service = "kv-daemon"

[[probes]]
id = "perm-survives-restart"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${KV_PORT}/kv/perm"

[[probes]]
id = "temp-stays-gone-after-restart"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${KV_PORT}/kv/temp"

[[probes]]
id = "explicit-parallel-lint"
kind = "command"
cmd = "true"
parallel = true
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, false);
        let p1: Vec<&str> = plan
            .phase1_waves
            .iter()
            .flatten()
            .map(|&i| m.probes[i].id())
            .collect();
        let p2: Vec<&str> = plan
            .phase2_ordered
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();

        // Pre-service static command and explicit `parallel = true` command run in Phase 1.
        assert_eq!(p1, vec!["go-race-tests", "explicit-parallel-lint"]);
        // Unannotated post-service `wait-expiry` stays in Phase 2 strictly between
        // `put-short-ttl` and `temp-expired-before-restart`.
        assert_eq!(
            p2,
            vec![
                "put-permanent",
                "put-short-ttl",
                "wait-expiry",
                "temp-expired-before-restart",
                "restart-kv",
                "perm-survives-restart",
                "temp-stays-gone-after-restart",
            ]
        );
    }

    #[test]
    fn execute_phase1_waves_respects_concurrency_bound_and_wave_barriers() {
        use std::sync::atomic::AtomicUsize;

        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let wave0_finished = AtomicUsize::new(0);

        let waves = vec![vec![0, 1, 2, 3, 4], vec![5]];
        let receipts = execute_phase1_waves(&waves, 2, |idx| {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            if idx == 5 {
                assert_eq!(
                    wave0_finished.load(Ordering::SeqCst),
                    5,
                    "wave 1 must not start until wave 0 finishes"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
            active.fetch_sub(1, Ordering::SeqCst);
            if idx < 5 {
                wave0_finished.fetch_add(1, Ordering::SeqCst);
            }
            ProbeReceipt {
                id: format!("p{idx}"),
                kind: "command".into(),
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms: 30,
                summary: "ok".into(),
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            }
        });

        assert_eq!(receipts.len(), 6);
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "concurrency must not exceed max_parallel=2, observed peak={}",
            peak.load(Ordering::SeqCst)
        );
        assert_eq!(
            receipts.keys().copied().collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn tier_fast_selects_fast_probes_with_dependencies_and_skips_full_probes_even_when_clean() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "api"
command = "python3 -m http.server ${API_PORT}"
auto_port_var = "API_PORT"

[[services]]
name = "heavy-ui"
command = "python3 -m http.server ${UI_PORT}"
auto_port_var = "UI_PORT"

[[probes]]
id = "setup-fixture"
kind = "command"
cmd = "true"
tier = "full"

[[probes]]
id = "fast-unit"
kind = "command"
cmd = "true"
tier = "fast"
depends_on = ["setup-fixture"]

[[probes]]
id = "fast-api"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/health"
tier = "fast"
uses_services = ["api"]

[[probes]]
id = "slow-e2e"
kind = "http"
url = "http://127.0.0.1:${UI_PORT}/"
tier = "full"
heavy = true
uses_services = ["heavy-ui"]
"#,
        )
        .unwrap();

        // Even with empty changed_paths (which normally forces Full), --tier fast stays in fast tier!
        let fast_plan = select_plan_with_options(
            &m,
            &[],
            None,
            false,
            Some(ProbeTier::Fast),
            &BTreeSet::new(),
        );
        assert_eq!(fast_plan.mode, ExecutionMode::TierFast);
        assert!(fast_plan.is_incremental());
        let selected_ids: Vec<&str> = fast_plan
            .selected_indices
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(selected_ids, vec!["setup-fixture", "fast-unit", "fast-api"]);
        assert_eq!(fast_plan.required_services, vec!["api"]);
        assert_eq!(fast_plan.skipped.len(), 1);
        assert_eq!(fast_plan.skipped[0].id, "slow-e2e");

        // --tier full runs every probe and service.
        let full_plan = select_plan_with_options(
            &m,
            &["src/a.rs".into()],
            None,
            false,
            Some(ProbeTier::Full),
            &BTreeSet::new(),
        );
        assert!(matches!(full_plan.mode, ExecutionMode::Full { .. }));
        assert_eq!(full_plan.selected_indices.len(), 4);
        assert!(full_plan.skipped.is_empty());
        assert_eq!(full_plan.required_services, vec!["api", "heavy-ui"]);
    }

    #[test]
    fn phase2_waves_parallelize_disjoint_readonly_service_probes() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "api"
command = "python3 -m http.server ${API_PORT}"
auto_port_var = "API_PORT"

[[services]]
name = "ui"
command = "python3 -m http.server ${UI_PORT}"
auto_port_var = "UI_PORT"

[[services]]
name = "cache"
command = "python3 -m http.server ${CACHE_PORT}"
auto_port_var = "CACHE_PORT"

[[services]]
name = "docs"
command = "python3 -m http.server ${DOCS_PORT}"
auto_port_var = "DOCS_PORT"

[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/health"
uses_services = ["api"]

[[probes]]
id = "ui-sweep"
kind = "browser_sweep"
base_url = "http://127.0.0.1:${UI_PORT}"
routes = ["/"]
uses_services = ["ui"]

[[probes]]
id = "cache-tcp"
kind = "tcp"
addr = "127.0.0.1:${CACHE_PORT}"
uses_services = ["cache"]

[[probes]]
id = "docs-dom"
kind = "browser_dom"
url = "http://127.0.0.1:${DOCS_PORT}/"
uses_services = ["docs"]
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, true);
        let wave_ids: Vec<Vec<&str>> = plan
            .phase2_waves
            .iter()
            .map(|w| w.iter().map(|&i| m.probes[i].id()).collect())
            .collect();
        assert_eq!(
            wave_ids,
            vec![vec!["api-health", "ui-sweep", "cache-tcp", "docs-dom"]]
        );
        // Legacy `phase2_ordered` stays intact in declaration order.
        let ordered_ids: Vec<&str> = plan
            .phase2_ordered
            .iter()
            .map(|&i| m.probes[i].id())
            .collect();
        assert_eq!(
            ordered_ids,
            vec!["api-health", "ui-sweep", "cache-tcp", "docs-dom"]
        );
    }

    #[test]
    fn phase2_waves_serialize_overlapping_services_restart_heavy_mutation_and_depends_on() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "api"
command = "python3 -m http.server ${API_PORT}"
auto_port_var = "API_PORT"

[[services]]
name = "ui"
command = "python3 -m http.server ${UI_PORT}"
auto_port_var = "UI_PORT"

[[services]]
name = "worker"
command = "python3 -m http.server ${WORKER_PORT}"
auto_port_var = "WORKER_PORT"

[[probes]]
id = "api-get-1"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/a"
uses_services = ["api"]

[[probes]]
id = "api-get-2"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/b"
uses_services = ["api"]
parallel = true

[[probes]]
id = "ui-sweep-1"
kind = "browser_sweep"
base_url = "http://127.0.0.1:${UI_PORT}"
routes = ["/"]
uses_services = ["ui"]

[[probes]]
id = "worker-dep-on-ui"
kind = "http"
url = "http://127.0.0.1:${WORKER_PORT}/status"
uses_services = ["worker"]
depends_on = ["ui-sweep-1"]

[[probes]]
id = "restart-api"
kind = "restart_service"
service = "api"
parallel = true

[[probes]]
id = "api-after-restart"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/health"
uses_services = ["api"]

[[probes]]
id = "ui-after-restart"
kind = "http"
url = "http://127.0.0.1:${UI_PORT}/health"
uses_services = ["ui"]

[[probes]]
id = "heavy-sweep"
kind = "browser_sweep"
base_url = "http://127.0.0.1:${UI_PORT}"
routes = ["/heavy"]
uses_services = ["ui"]
heavy = true
parallel = true

[[probes]]
id = "no-parallel-api"
kind = "http"
url = "http://127.0.0.1:${API_PORT}/serial"
uses_services = ["api"]
parallel = false

[[probes]]
id = "mutate-api"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${API_PORT}/items"
uses_services = ["api"]

[[probes]]
id = "mutation-suite"
kind = "mutation"
cmd = "true"
uses_services = ["worker"]
parallel = true
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, true);
        let wave_ids: Vec<Vec<&str>> = plan
            .phase2_waves
            .iter()
            .map(|w| w.iter().map(|&i| m.probes[i].id()).collect())
            .collect();

        // Segment 1 before `restart-api`:
        // - wave 0: `api-get-1` (api) + `ui-sweep-1` (ui) run in parallel!
        // - wave 1: `api-get-2` (overlaps `api` even with `parallel = true`!) + `worker-dep-on-ui` (depends_on `ui-sweep-1`)
        // Barrier: `restart-api` runs strictly ALONE (even with `parallel = true`)!
        // Segment 2 after `restart-api`:
        // - `api-after-restart` (api) + `ui-after-restart` (ui) share a wave!
        // Barriers after that:
        // - `heavy-sweep` (`heavy = true`) runs ALONE!
        // - `no-parallel-api` (`parallel = false`) runs ALONE!
        // - `mutate-api` (`POST` without `parallel = true`) runs ALONE!
        // - `mutation-suite` (`kind = "mutation"`) runs ALONE!
        assert_eq!(
            wave_ids,
            vec![
                vec!["api-get-1", "ui-sweep-1"],
                vec!["api-get-2", "worker-dep-on-ui"],
                vec!["restart-api"],
                vec!["api-after-restart", "ui-after-restart"],
                vec!["heavy-sweep"],
                vec!["no-parallel-api"],
                vec!["mutate-api"],
                vec!["mutation-suite"],
            ]
        );
    }

    #[test]
    fn phase2_waves_detect_transitive_shared_backend_and_empty_uses_services() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "db"
command = "python3 -m http.server ${DB_PORT}"
auto_port_var = "DB_PORT"

[[services]]
name = "api-a"
command = "python3 -m http.server ${A_PORT}"
auto_port_var = "A_PORT"
env = { DB = "http://127.0.0.1:${DB_PORT}" }

[[services]]
name = "api-b"
command = "python3 -m http.server ${B_PORT}"
auto_port_var = "B_PORT"
env = { DB = "http://127.0.0.1:${DB_PORT}" }

[[services]]
name = "standalone"
command = "python3 -m http.server ${S_PORT}"
auto_port_var = "S_PORT"

[[probes]]
id = "check-a"
kind = "http"
url = "http://127.0.0.1:${A_PORT}/"
uses_services = ["api-a"]

[[probes]]
id = "check-b"
kind = "http"
url = "http://127.0.0.1:${B_PORT}/"
uses_services = ["api-b"]

[[probes]]
id = "check-standalone"
kind = "http"
url = "http://127.0.0.1:${S_PORT}/"
uses_services = ["standalone"]

[[probes]]
id = "unscoped-fixed-port"
kind = "http"
url = "http://127.0.0.1:9999/health"

[[probes]]
id = "interactive-dom"
kind = "browser_dom"
url = "http://127.0.0.1:${S_PORT}/"
eval_js = "document.title"
uses_services = ["standalone"]
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, true);
        let wave_ids: Vec<Vec<&str>> = plan
            .phase2_waves
            .iter()
            .map(|w| w.iter().map(|&i| m.probes[i].id()).collect())
            .collect();

        // `api-a` and `api-b` share transitive `db` -> serialized across waves 0 & 1!
        // `standalone` is disjoint from `db`/`api-a` -> shares wave 0 with `check-a`!
        // `unscoped-fixed-port` has empty `uses_services` -> exclusive barrier!
        // `interactive-dom` has `eval_js` -> exclusive barrier!
        assert_eq!(
            wave_ids,
            vec![
                vec!["check-a", "check-standalone"],
                vec!["check-b"],
                vec!["unscoped-fixed-port"],
                vec!["interactive-dom"],
            ]
        );
    }

    #[test]
    fn phase2_waves_allow_explicit_parallel_true_on_disjoint_probes() {
        let m = parse_manifest(
            r#"
version = 1

[[services]]
name = "svc-a"
command = "true"
auto_port_var = "A_PORT"

[[services]]
name = "svc-b"
command = "true"
auto_port_var = "B_PORT"

[[probes]]
id = "post-a"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${A_PORT}/write"
uses_services = ["svc-a"]
parallel = true

[[probes]]
id = "post-b"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${B_PORT}/write"
uses_services = ["svc-b"]
parallel = true
"#,
        )
        .unwrap();

        let plan = select_plan(&m, &[], None, true);
        let wave_ids: Vec<Vec<&str>> = plan
            .phase2_waves
            .iter()
            .map(|w| w.iter().map(|&i| m.probes[i].id()).collect())
            .collect();
        assert_eq!(wave_ids, vec![vec!["post-a", "post-b"]]);
    }

    #[test]
    fn execute_phase2_waves_and_exclusive_callback_respect_barriers_and_concurrency() {
        use std::sync::atomic::AtomicUsize;

        let waves = vec![vec![0, 1, 2], vec![3], vec![4, 5]];
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let mut exclusive_ran = Vec::new();

        let out = execute_phase2_waves_with(
            &waves,
            2,
            |idx| {
                assert_eq!(
                    active.load(Ordering::SeqCst),
                    0,
                    "exclusive wave must run with zero parallel probes active"
                );
                exclusive_ran.push(idx);
                format!("excl:{idx}")
            },
            |idx| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(25));
                active.fetch_sub(1, Ordering::SeqCst);
                format!("par:{idx}")
            },
        );

        assert_eq!(exclusive_ran, vec![3]);
        assert!(peak.load(Ordering::SeqCst) <= 2);
        assert_eq!(out.len(), 6);
        assert_eq!(out.get(&3).map(String::as_str), Some("excl:3"));
        assert_eq!(out.get(&0).map(String::as_str), Some("par:0"));
        assert_eq!(out.get(&5).map(String::as_str), Some("par:5"));

        // Direct `execute_phase2_waves` helper produces identical keys.
        let simple = execute_phase2_waves(&waves, 3, |idx| idx * 10);
        assert_eq!(
            simple.into_iter().collect::<Vec<_>>(),
            vec![(0, 0), (1, 10), (2, 20), (3, 30), (4, 40), (5, 50)]
        );
    }
}
