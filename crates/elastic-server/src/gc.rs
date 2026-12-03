use std::collections::{HashMap, HashSet};

use elastic_core::{
    choose_victims, eligible_for_removal, now_ms, ArtifactInfo, ArtifactState, GcCandidate,
    GcReport, GcRequest,
};
use serde_json::json;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

pub type GcResult<T> = Result<T, ApiError>;

pub fn run_gc(state: &AppState, request: GcRequest) -> GcResult<GcReport> {
    let settings = state.settings_snapshot();
    let started_at = now_ms();
    let run_id = Uuid::new_v4().to_string();
    let reason = request.reason.unwrap_or_else(|| "manual".to_string());
    let live_bytes_before = state
        .db
        .live_bytes()
        .map_err(|err| ApiError::db("read live bytes", err))?;
    let mut report = GcReport {
        run_id: run_id.clone(),
        reason: reason.clone(),
        dry_run: request.dry_run,
        started_at,
        finished_at: started_at,
        cache_limit_bytes: settings.cache_limit_bytes,
        live_bytes_before,
        ..GcReport::default()
    };

    state
        .db
        .purge_expired_leases(started_at)
        .map_err(|err| ApiError::db("purge leases", err))?;

    if !request.dry_run {
        match crate::service::validate_all_local_locations(state) {
            Ok((checked, invalid)) if checked > 0 => {
                report.notes.push(format!(
                    "validated {checked} file location(s), {invalid} are gone or changed"
                ));
            }
            Ok(_) => {}
            Err(err) => report
                .notes
                .push(format!("location validation failed: {err}")),
        }
    }

    if request.dry_run {
        let candidates = state
            .db
            .gc_candidates(ArtifactState::Live, started_at)
            .map_err(|err| ApiError::db("load GC candidates", err))?;
        let eligible: Vec<&GcCandidate> = candidates
            .iter()
            .filter(|candidate| eligible_for_removal(candidate, settings.pin_enabled))
            .collect();
        report.skipped_pinned = candidates
            .iter()
            .filter(|candidate| candidate.pinned && settings.pin_enabled)
            .count();
        report.skipped_leased = candidates
            .iter()
            .filter(|candidate| candidate.leased)
            .count();
        report.notes.push(format!(
            "dry run: {} artifact(s) would be collected ({} bytes)",
            eligible.len(),
            eligible.iter().map(|c| c.size_bytes).sum::<u64>()
        ));
        report.finished_at = now_ms();
        report.live_bytes_after = report.live_bytes_before;
        report.trash_bytes_after = state
            .db
            .trash_bytes()
            .map_err(|err| ApiError::db("read trash bytes", err))?;
        return Ok(report);
    }

    // 1. Reference-aware orphan collection.  Repeat because removing a parent
    //    can make a child artifact unreferenced.
    for _ in 0..64 {
        let candidates = state
            .db
            .gc_candidates(ArtifactState::Live, started_at)
            .map_err(|err| ApiError::db("load GC candidates", err))?;
        report.skipped_pinned = report.skipped_pinned.max(
            candidates
                .iter()
                .filter(|c| c.pinned && settings.pin_enabled)
                .count(),
        );
        report.skipped_leased = report
            .skipped_leased
            .max(candidates.iter().filter(|c| c.leased).count());
        let victims: Vec<&GcCandidate> = candidates
            .iter()
            .filter(|candidate| eligible_for_removal(candidate, settings.pin_enabled))
            .collect();
        if victims.is_empty() {
            break;
        }
        let mut progress = false;
        for candidate in victims {
            if settings.trash_enabled {
                state
                    .db
                    .set_artifact_state(&candidate.id, ArtifactState::Trash, Some(started_at))
                    .map_err(|err| ApiError::db("trash artifact", err))?;
                report.trashed += 1;
                progress = true;
            } else if delete_artifact(state, &candidate.id, &mut report)? {
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }

    // 2. Cache size pressure.  This is the only path allowed to remove data
    //    that is still unreferenced but has a high rebuild cost; references,
    //    pins, leases and live dependents are always honored.
    if settings.cache_limit_bytes > 0 {
        for _ in 0..64 {
            let live = state
                .db
                .live_bytes()
                .map_err(|err| ApiError::db("read live bytes", err))?;
            if live <= settings.cache_limit_bytes {
                break;
            }
            let candidates = state
                .db
                .gc_candidates(ArtifactState::Live, started_at)
                .map_err(|err| ApiError::db("load candidates for pressure", err))?;
            let to_free = live - settings.cache_limit_bytes;
            let victims = choose_victims(&candidates, to_free, started_at, settings.pin_enabled);
            if victims.is_empty() {
                report.notes.push(format!(
                    "cache is {live} bytes but no unreferenced artifact can be removed; limit {}",
                    settings.cache_limit_bytes
                ));
                break;
            }
            for victim in victims {
                delete_artifact(state, &victim, &mut report)?;
            }
        }
    }

    // 3. Trash retention and trash-bin size management.
    if settings.trash_enabled {
        purge_aged_trash(
            state,
            settings.trash_retention_secs,
            settings.pin_enabled,
            &mut report,
            started_at,
        )?;
        for _ in 0..64 {
            let trash = state
                .db
                .trash_bytes()
                .map_err(|err| ApiError::db("read trash bytes", err))?;
            if trash <= settings.trash_limit_bytes {
                break;
            }
            let candidates = state
                .db
                .gc_candidates(ArtifactState::Trash, started_at)
                .map_err(|err| ApiError::db("load trash candidates", err))?;
            let to_free = trash - settings.trash_limit_bytes;
            let victims = choose_victims(&candidates, to_free, started_at, settings.pin_enabled);
            if victims.is_empty() {
                break;
            }
            let mut progress = false;
            for victim in victims {
                if delete_artifact(state, &victim, &mut report)? {
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
    } else {
        // The user disabled the trash bin: remove everything that is already
        // in it.
        let candidates = state
            .db
            .gc_candidates(ArtifactState::Trash, started_at)
            .map_err(|err| ApiError::db("load trash candidates", err))?;
        for candidate in candidates {
            if eligible_for_removal(&candidate, settings.pin_enabled) {
                delete_artifact(state, &candidate.id, &mut report)?;
            }
        }
    }

    report.finished_at = now_ms();
    report.live_bytes_after = state
        .db
        .live_bytes()
        .map_err(|err| ApiError::db("read live bytes", err))?;
    report.trash_bytes_after = state
        .db
        .trash_bytes()
        .map_err(|err| ApiError::db("read trash bytes", err))?;
    state
        .db
        .insert_gc_run(&report)
        .map_err(|err| ApiError::db("record GC run", err))?;
    crate::metrics::Metrics::inc(&state.metrics.gc_runs);
    state.log(
        "gc",
        format!(
            "GC {reason}: trashed {}, deleted {}, freed {} bytes",
            report.trashed, report.deleted, report.bytes_freed
        ),
        json!({
            "run_id": run_id,
            "reason": reason,
            "trashed": report.trashed,
            "deleted": report.deleted,
            "bytes_freed": report.bytes_freed,
            "live_bytes_before": report.live_bytes_before,
            "live_bytes_after": report.live_bytes_after,
            "trash_bytes_after": report.trash_bytes_after,
            "notes": report.notes,
        }),
    );
    Ok(report)
}

fn delete_artifact(state: &AppState, artifact_id: &str, report: &mut GcReport) -> GcResult<bool> {
    let record = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact for deletion", err))?;
    let Some(record) = record else {
        return Ok(false);
    };
    let size = record.info.size_bytes;
    let blob = state
        .db
        .purge_artifact(artifact_id)
        .map_err(|err| ApiError::db("purge artifact", err))?;
    if let Some(blob) = blob {
        let references = state
            .db
            .blob_reference_count(&blob)
            .map_err(|err| ApiError::db("count blob references", err))?;
        if references == 0 {
            let _ = state.store.delete(&blob);
        }
    }
    report.deleted += 1;
    report.bytes_freed = report.bytes_freed.saturating_add(size);
    Ok(true)
}

fn purge_aged_trash(
    state: &AppState,
    retention_secs: u64,
    pins_enabled: bool,
    report: &mut GcReport,
    now: u64,
) -> GcResult<()> {
    if retention_secs == 0 {
        return Ok(());
    }
    let cutoff = now.saturating_sub(retention_secs.saturating_mul(1_000));
    let records = state
        .db
        .list_artifacts(Some(ArtifactState::Trash), 100_000)
        .map_err(|err| ApiError::db("list trash", err))?;
    let candidates: HashMap<String, GcCandidate> = state
        .db
        .gc_candidates(ArtifactState::Trash, now)
        .map_err(|err| ApiError::db("load trash candidates", err))?
        .into_iter()
        .map(|candidate| (candidate.id.clone(), candidate))
        .collect();
    for record in records {
        if record.info.trashed_at.unwrap_or(now) > cutoff {
            continue;
        }
        if let Some(candidate) = candidates.get(&record.info.id) {
            if eligible_for_removal(candidate, pins_enabled) {
                delete_artifact(state, &record.info.id, report)?;
            }
        }
    }
    Ok(())
}

pub fn list_trash(state: &AppState) -> GcResult<Vec<ArtifactInfo>> {
    let records = state
        .db
        .list_artifacts(Some(ArtifactState::Trash), 100_000)
        .map_err(|err| ApiError::db("list trash", err))?;
    Ok(state.artifact_records_to_infos(&records))
}

pub fn restore_artifact(state: &AppState, artifact_id: &str) -> GcResult<ArtifactInfo> {
    let mut restored = HashSet::new();
    restore_recursive(state, artifact_id, &mut restored)?;
    let record = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("reload restored artifact", err))?
        .ok_or_else(|| ApiError::not_found("artifact no longer exists"))?;
    state.log(
        "gc",
        format!("restored artifact {artifact_id} from trash"),
        json!({ "artifact_id": artifact_id, "restored": restored.len() }),
    );
    Ok(state.artifact_info(&record))
}

fn restore_recursive(
    state: &AppState,
    artifact_id: &str,
    restored: &mut HashSet<String>,
) -> GcResult<()> {
    if !restored.insert(artifact_id.to_string()) {
        return Ok(());
    }
    let record = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact to restore", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    if record.info.state == ArtifactState::Trash {
        state
            .db
            .set_artifact_state(artifact_id, ArtifactState::Live, None)
            .map_err(|err| ApiError::db("restore artifact", err))?;
        state
            .db
            .touch_artifact(artifact_id, now_ms())
            .map_err(|err| ApiError::db("touch restored artifact", err))?;
    }
    let dependencies = state
        .db
        .artifact_dependencies(artifact_id)
        .map_err(|err| ApiError::db("load restored dependencies", err))?;
    for dependency in dependencies {
        restore_recursive(state, &dependency.info.id, restored)?;
    }
    Ok(())
}

pub fn purge_trash_artifact(state: &AppState, artifact_id: &str) -> GcResult<bool> {
    let record = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load trash artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    if record.info.state != ArtifactState::Trash {
        return Err(ApiError::conflict(
            "not_trashed",
            "only artifacts in the trash bin can be purged",
        ));
    }
    let detail = crate::service::artifact_detail(state, artifact_id)?;
    if !detail.deletable {
        return Err(ApiError::conflict(
            "artifact_protected",
            "artifact is still referenced, pinned, leased or has live dependents",
        )
        .with_details(json!({ "retention_reasons": detail.retention_reasons })));
    }
    let mut report = GcReport::default();
    let deleted = delete_artifact(state, artifact_id, &mut report)?;
    state.log(
        "gc",
        format!("purged artifact {artifact_id} from trash"),
        json!({ "artifact_id": artifact_id, "deleted": deleted }),
    );
    Ok(deleted)
}

pub fn purge_all_trash(state: &AppState) -> GcResult<usize> {
    let pins_enabled = state.settings_snapshot().pin_enabled;
    let mut report = GcReport::default();
    let mut purged = 0;
    // Removing a parent can make a child eligible, so repeat until no more
    // trash artifact can be removed.
    for _ in 0..64 {
        let candidates = state
            .db
            .gc_candidates(ArtifactState::Trash, now_ms())
            .map_err(|err| ApiError::db("load trash candidates", err))?;
        let mut progress = 0;
        for candidate in candidates {
            if eligible_for_removal(&candidate, pins_enabled)
                && delete_artifact(state, &candidate.id, &mut report)?
            {
                progress += 1;
            }
        }
        if progress == 0 {
            break;
        }
        purged += progress;
    }
    state.log(
        "gc",
        format!("purged {purged} trash artifact(s)"),
        json!({ "purged": purged, "bytes_freed": report.bytes_freed }),
    );
    Ok(purged)
}
