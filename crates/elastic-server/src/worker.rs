use std::path::PathBuf;
use std::time::Duration;

use elastic_core::{now_ms, ArtifactKind};
use serde_json::json;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::state::AppState;

pub fn spawn_local_worker(state: AppState, poll_ms: u64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let worker_id = format!("local-{}", std::process::id());
        let worker = elastic_core::WorkerInfo {
            worker_id: worker_id.clone(),
            url: None,
            kind: "local".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            max_concurrency: state.settings_snapshot().max_concurrent_actions as u32,
            status: "online".into(),
            registered_at: now_ms(),
            last_seen: now_ms(),
        };
        let _ = state.db.upsert_worker(&worker);
        let mut tasks: JoinSet<()> = JoinSet::new();
        loop {
            let settings = state.settings_snapshot();
            let concurrency = settings.max_concurrent_actions.max(1);
            while tasks.len() < concurrency {
                match state.db.claim_action(&worker_id, now_ms()) {
                    Ok(Some(action)) => {
                        let _ = state.db.touch_worker(&worker_id, now_ms());
                        state.log(
                            "worker",
                            format!("local worker claimed action {}", action.id),
                            json!({ "action_id": action.id, "worker_id": worker_id }),
                        );
                        let task_state = state.clone();
                        tasks.spawn(async move {
                            if let Err(err) =
                                execute_action(task_state.clone(), action.clone()).await
                            {
                                tracing::error!("action {} failed: {err}", action.id);
                                let _ = crate::service::finish_action_failure(
                                    &task_state,
                                    &action.id,
                                    &err.to_string(),
                                );
                            }
                        });
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!("claim action failed: {err}");
                        break;
                    }
                }
            }
            while tasks.try_join_next().is_some() {}
            tokio::time::sleep(Duration::from_millis(poll_ms.max(10))).await;
        }
    })
}

async fn execute_action(
    state: AppState,
    action: elastic_core::ActionInfo,
) -> crate::error::ApiResult<()> {
    let action_id = action.id.clone();
    let temp = tempfile::tempdir()
        .map_err(|err| crate::error::ApiError::internal(format!("create workdir: {err}")))?;
    let mut env = action.env.clone();
    let workdir: PathBuf;
    let mut lease_ids = Vec::new();
    if let Some(module_checksum) = &action.module_checksum {
        let package = state
            .db
            .package_by_checksum(module_checksum)
            .map_err(|err| crate::error::ApiError::db("load package for action", err))?
            .ok_or_else(|| {
                crate::error::ApiError::internal(format!(
                    "no package is registered for module checksum {module_checksum}"
                ))
            })?;
        let source = state
            .db
            .get_artifact(&package.source_artifact_id)
            .map_err(|err| crate::error::ApiError::db("load source artifact", err))?
            .ok_or_else(|| {
                crate::error::ApiError::internal("package source artifact is missing")
            })?;
        let blob = source
            .blob
            .as_ref()
            .ok_or_else(|| crate::error::ApiError::internal("package source blob is missing"))?;
        let bytes = state
            .store
            .get(blob)
            .map_err(|err| crate::error::ApiError::internal(format!("read source blob: {err}")))?;
        elastic_core::extract_tar_gz(&bytes, temp.path())
            .map_err(|err| crate::error::ApiError::internal(format!("extract source: {err}")))?;
        workdir = temp.path().to_path_buf();

        let now = now_ms();
        let lease_id = Uuid::new_v4().to_string();
        state
            .db
            .add_lease(
                &lease_id,
                &source.info.id,
                &format!("action:{action_id}"),
                now + action.timeout_secs.saturating_mul(1_000) + 60_000,
                now,
            )
            .map_err(|err| crate::error::ApiError::db("lease source artifact", err))?;
        lease_ids.push(lease_id);

        let deps_dir = temp.path().join(".elastic-deps");
        std::fs::create_dir_all(&deps_dir)
            .map_err(|err| crate::error::ApiError::internal(err.to_string()))?;
        let mut dep_index = 0usize;
        let dependencies = state
            .db
            .artifact_dependencies(
                action
                    .artifact_id
                    .as_deref()
                    .unwrap_or(&package.source_artifact_id),
            )
            .map_err(|err| crate::error::ApiError::db("load action dependencies", err))?;
        for dependency in dependencies {
            if dependency.info.kind != ArtifactKind::Binary {
                continue;
            }
            let Some(blob) = &dependency.blob else {
                continue;
            };
            let name = dependency
                .info
                .metadata
                .get("package_name")
                .and_then(|value| value.as_str())
                .map(|value| value.to_string())
                .unwrap_or_else(|| format!("dep-{dep_index}"));
            let version = dependency
                .info
                .metadata
                .get("package_version")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            let directory = deps_dir.join(format!("{name}-{version}"));
            std::fs::create_dir_all(&directory)
                .map_err(|err| crate::error::ApiError::internal(err.to_string()))?;
            let bytes = state.store.get(blob).map_err(|err| {
                crate::error::ApiError::internal(format!("read dependency blob: {err}"))
            })?;
            elastic_core::extract_tar_gz(&bytes, &directory).map_err(|err| {
                crate::error::ApiError::internal(format!("extract dependency: {err}"))
            })?;
            let upper = name
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() {
                        character.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            env.insert(
                format!("ELASTIC_DEP_{upper}_DIR"),
                directory.display().to_string(),
            );
            dep_index += 1;
        }
        if dep_index > 0 {
            env.insert("ELASTIC_DEPS_DIR".into(), deps_dir.display().to_string());
        }
        env.insert("ELASTIC_PACKAGE_DIR".into(), workdir.display().to_string());
    } else if let Some(cwd) = &action.cwd {
        workdir = PathBuf::from(cwd);
    } else {
        workdir = std::env::current_dir()
            .map_err(|err| crate::error::ApiError::internal(err.to_string()))?;
    }
    env.insert("ELASTIC_BUILD_PROFILE".into(), action.profile.to_string());
    env.insert("ELASTIC_OPT_LEVEL".into(), action.optimization.to_string());
    env.insert("ELASTIC_TARGET_OS".into(), action.target.os.clone());
    env.insert("ELASTIC_TARGET_ARCH".into(), action.target.arch.clone());
    env.insert(
        "ELASTIC_COMPILER_VERSION".into(),
        action.target.compiler_version.clone(),
    );
    env.insert("ELASTIC_ACTION_ID".into(), action.id.clone());
    if action.threads > 0 {
        env.insert("ELASTIC_THREADS".into(), action.threads.to_string());
    }

    state.log(
        "worker",
        format!("executing action {action_id}"),
        json!({
            "action_id": action_id,
            "command": action.command,
            "workdir": workdir,
            "target": action.target,
            "optimization": action.optimization,
        }),
    );

    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(&action.command)
        .current_dir(&workdir)
        .envs(&env)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = tokio::time::timeout(
        Duration::from_secs(action.timeout_secs.max(1)),
        command.output(),
    )
    .await;
    for lease_id in &lease_ids {
        let _ = state.db.delete_lease(lease_id);
    }
    let output = match result {
        Err(_) => {
            crate::service::finish_action_failure(
                &state,
                &action_id,
                &format!("action timed out after {} seconds", action.timeout_secs),
            )?;
            return Ok(());
        }
        Ok(Err(err)) => {
            crate::service::finish_action_failure(
                &state,
                &action_id,
                &format!("spawn command failed: {err}"),
            )?;
            return Ok(());
        }
        Ok(Ok(output)) => output,
    };
    let stdout = truncate(&String::from_utf8_lossy(&output.stdout), 8_000);
    let stderr = truncate(&String::from_utf8_lossy(&output.stderr), 8_000);
    if !output.status.success() {
        crate::service::finish_action_failure(
            &state,
            &action_id,
            &format!(
                "command exited with {}: {}",
                output.status,
                if stderr.is_empty() {
                    stdout.clone()
                } else {
                    stderr.clone()
                }
            ),
        )?;
        state.log(
            "worker",
            format!("action {action_id} failed with {}", output.status),
            json!({ "action_id": action_id, "stdout": stdout, "stderr": stderr }),
        );
        return Ok(());
    }

    let bundle = if action.outputs.is_empty() {
        elastic_core::archive::empty_bundle()
    } else {
        elastic_core::create_bundle_from_paths(&workdir, &action.outputs)
    }
    .map_err(|err| crate::error::ApiError::internal(format!("bundle outputs: {err}")))?;
    let blob = state
        .store
        .put(&bundle)
        .map_err(|err| crate::error::ApiError::internal(format!("store outputs: {err}")))?;
    let mut metadata = json!({
        "outputs": action.outputs,
        "stdout": stdout,
        "stderr": stderr,
        "compiler_version": action.target.compiler_version,
        "profile": action.profile,
        "optimization": action.optimization,
        "target": action.target,
    });
    if let Some(module_checksum) = &action.module_checksum {
        if let Ok(Some(package)) = state.db.package_by_checksum(module_checksum) {
            metadata["package_name"] = json!(package.name);
            metadata["package_version"] = json!(package.version);
        }
    }
    crate::service::finish_action_success(
        &state,
        &action_id,
        Some(blob),
        bundle.len() as u64,
        metadata,
    )?;
    state.log(
        "worker",
        format!("action {action_id} completed"),
        json!({ "action_id": action_id, "stdout": stdout, "stderr": stderr }),
    );
    Ok(())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut result: String = text.chars().take(max).collect();
        result.push('…');
        result
    }
}

pub fn spawn_action_reaper(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let settings = state.settings_snapshot();
            let running = state
                .db
                .list_actions(Some("running"), 10_000)
                .unwrap_or_default();
            let now = now_ms();
            for action in running {
                let started = action.started_at.unwrap_or(now);
                if now.saturating_sub(started) <= action.timeout_secs.saturating_mul(1_000) {
                    continue;
                }
                if action.attempts as u32 >= settings.max_action_retries {
                    let _ = crate::service::finish_action_failure(
                        &state,
                        &action.id,
                        "action lease expired and retry limit was reached",
                    );
                } else if state
                    .db
                    .requeue_action(&action.id, "action lease expired")
                    .is_ok()
                {
                    state.log(
                        "worker",
                        format!("requeued expired action {}", action.id),
                        json!({ "action_id": action.id, "attempts": action.attempts }),
                    );
                }
            }
        }
    })
}
