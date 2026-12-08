//! OpenCode Go account and quota command handlers.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use pa_core::auth::{AuthCredential, AuthStorage};
use pa_core::opencode_go::accounts::OpenCodeGoAccountStore;
use pa_core::opencode_go::quota::{
    fetch_usage, iso8601_utc, usage_base, UsageStatus, UsageWindows,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

const PROVIDER: &str = "opencode-go";
const CACHE_TTL_MS: u64 = 30_000;
/// The quota panel reads every catalog account once on open. Cap the fan-out
/// so a batch cannot trade one slow upstream for an unbounded wall clock.
const ALL_QUOTA_CONCURRENCY: usize = 8;

#[derive(Clone)]
struct CachedQuota {
    windows: UsageWindows,
    fetched_at_ms: u64,
}

struct QuotaResult {
    windows: Option<UsageWindows>,
    fetched_at_ms: Option<u64>,
    stale: bool,
    error: Option<String>,
}

static QUOTA_CACHE: OnceLock<Mutex<HashMap<String, CachedQuota>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, CachedQuota>> {
    QUOTA_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

fn stored_api_key(auth: &AuthStorage) -> Option<String> {
    auth.get_all()
        .credential(PROVIDER)
        .and_then(|credential| match credential {
            AuthCredential::ApiKey { key, .. } if !key.is_empty() => Some(key),
            _ => None,
        })
}

fn credential_source(auth: &mut AuthStorage) -> &'static str {
    if stored_api_key(auth).is_some() {
        return "stored";
    }
    if auth.get_api_key(PROVIDER).is_some() {
        return "environment";
    }
    "none"
}

fn account_id_for_key(store: &OpenCodeGoAccountStore, key: Option<&str>) -> Option<String> {
    key.and_then(|key| store.find_key(key))
        .map(|account| account.id.clone())
}

fn account_rows(store: &OpenCodeGoAccountStore, active: Option<&str>) -> Vec<Value> {
    store
        .accounts()
        .iter()
        .map(|account| {
            json!({
                "id": account.id,
                "name": account.name,
                "active": active == Some(account.id.as_str()),
            })
        })
        .collect()
}

fn summary_data(store: &OpenCodeGoAccountStore, auth: &mut AuthStorage) -> Value {
    let stored_key = stored_api_key(auth);
    let active = account_id_for_key(store, stored_key.as_deref());
    let accounts = account_rows(store, active.as_deref());
    json!({
        "provider": PROVIDER,
        "credentialSource": credential_source(auth),
        "activeAccountId": active,
        "accounts": accounts,
    })
}

async fn cached_quota(key: &str, refresh: bool) -> QuotaResult {
    let base = usage_base();
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    let cache_key = format!("{:?}", hasher.finalize());
    let now = now_ms();
    if !refresh {
        if let Ok(guard) = cache().lock() {
            if let Some(entry) = guard.get(&cache_key) {
                if now.saturating_sub(entry.fetched_at_ms) < CACHE_TTL_MS {
                    return QuotaResult {
                        windows: Some(entry.windows.clone()),
                        fetched_at_ms: Some(entry.fetched_at_ms),
                        stale: false,
                        error: None,
                    };
                }
            }
        }
    }
    match fetch_usage(&base, key).await {
        Ok(windows) => {
            if let Ok(mut guard) = cache().lock() {
                guard.insert(
                    cache_key,
                    CachedQuota {
                        windows: windows.clone(),
                        fetched_at_ms: now,
                    },
                );
            }
            QuotaResult {
                windows: Some(windows),
                fetched_at_ms: Some(now),
                stale: false,
                error: None,
            }
        }
        Err(error) => {
            let previous = cache()
                .lock()
                .ok()
                .and_then(|guard| guard.get(&cache_key).cloned());
            match previous {
                Some(previous) => QuotaResult {
                    windows: Some(previous.windows),
                    fetched_at_ms: Some(previous.fetched_at_ms),
                    stale: true,
                    error: Some(error.message().to_string()),
                },
                None => QuotaResult {
                    windows: None,
                    fetched_at_ms: None,
                    stale: false,
                    error: Some(error.message().to_string()),
                },
            }
        }
    }
}

async fn quota_data(account_id: Option<String>, key: Option<String>, refresh: bool) -> Value {
    let Some(key) = key else {
        return json!({
            "accountId": Value::Null,
            "status": "no-credential",
            "rolling": Value::Null,
            "weekly": Value::Null,
            "monthly": Value::Null,
            "fetchedAt": Value::Null,
            "stale": false,
            "error": Value::Null,
        });
    };
    let result = cached_quota(&key, refresh).await;
    let Some(windows) = result.windows else {
        return json!({
            "accountId": account_id,
            "status": "unavailable",
            "rolling": Value::Null,
            "weekly": Value::Null,
            "monthly": Value::Null,
            "fetchedAt": Value::Null,
            "stale": false,
            "error": result.error,
        });
    };
    let status = if [&windows.rolling, &windows.weekly, &windows.monthly]
        .iter()
        .any(|window| window.status == UsageStatus::RateLimited)
    {
        "rate-limited"
    } else {
        "ok"
    };
    json!({
        "accountId": account_id,
        "status": status,
        "rolling": windows.rolling,
        "weekly": windows.weekly,
        "monthly": windows.monthly,
        "fetchedAt": result.fetched_at_ms.map(iso8601_utc),
        "stale": result.stale,
        "error": result.error,
    })
}

async fn build_state(worker: &Worker, refresh: bool, include_all_quotas: bool) -> Value {
    let store = OpenCodeGoAccountStore::open(&worker.config.agent_dir);
    let mut auth = AuthStorage::create(&worker.config.agent_dir);
    auth.reload();
    let stored_key = stored_api_key(&auth);
    let session_override = worker.engine.request_api_key_override(PROVIDER);
    let session_account_id = account_id_for_key(&store, session_override.as_deref());
    let active_account_id = account_id_for_key(&store, stored_key.as_deref());
    let session_key_unlisted = session_override
        .as_deref()
        .is_some_and(|key| store.find_key(key).is_none());
    let effective_account_id = if session_override.is_some() {
        session_account_id.clone()
    } else {
        active_account_id.clone()
    };
    let effective_key = session_override
        .clone()
        .or_else(|| stored_key.clone())
        .or_else(|| auth.get_api_key(PROVIDER));
    let account_list = store.accounts().to_vec();
    let mut account_quotas: HashMap<String, Value> = HashMap::new();
    if include_all_quotas {
        let fetched =
            futures::stream::iter(account_list.iter().cloned().map(|account| async move {
                let id = account.id.clone();
                let quota = quota_data(Some(account.id), Some(account.key), refresh).await;
                (id, quota)
            }))
            .buffer_unordered(ALL_QUOTA_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        account_quotas.extend(fetched);
    }
    let quota = if include_all_quotas {
        match effective_account_id
            .as_deref()
            .and_then(|id| account_quotas.get(id))
        {
            Some(quota) => quota.clone(),
            None => quota_data(effective_account_id.clone(), effective_key, refresh).await,
        }
    } else {
        quota_data(effective_account_id.clone(), effective_key, refresh).await
    };
    let account_quotas = if include_all_quotas {
        account_list
            .iter()
            .filter_map(|account| account_quotas.get(&account.id).cloned())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let accounts = account_rows(&store, active_account_id.as_deref());
    let mut data = json!({
        "provider": PROVIDER,
        "credentialSource": credential_source(&mut auth),
        "activeAccountId": active_account_id,
        "sessionAccountId": session_account_id,
        "sessionKeyUnlisted": session_key_unlisted,
        "effectiveAccountId": effective_account_id,
        "accounts": accounts,
        "quota": quota,
    });
    if include_all_quotas {
        if let Some(object) = data.as_object_mut() {
            object.insert("accountQuotas".to_string(), json!(account_quotas));
        }
    }
    data
}

/// Handle the session-plane `get_opencode_go_state` command.
pub(crate) async fn handle_get_state(
    worker: &Worker,
    command_type: &str,
    payload: &Value,
) -> DaemonResponse {
    if let Err(response) = worker.require_created(command_type) {
        return response;
    }
    let refresh = payload
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_all_quotas = payload
        .get("includeAllQuotas")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let data = build_state(worker, refresh, include_all_quotas).await;
    response_success(None, command_type, Some(data))
}

/// Handle the session-plane `switch_opencode_go_account` command.
pub(crate) async fn handle_switch(
    worker: &Worker,
    command_type: &str,
    payload: &Value,
) -> DaemonResponse {
    if let Err(response) = worker.require_created(command_type) {
        return response;
    }
    let account_id = match payload.get("accountId") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.trim().is_empty() => Some(id.trim().to_string()),
        Some(_) => {
            return response_failure(None, command_type, "Invalid OpenCode Go account id", None)
        }
    };
    let store = OpenCodeGoAccountStore::open(&worker.config.agent_dir);
    let key = match account_id.as_deref() {
        Some(id) => match store.get(id) {
            Some(account) => Some(account.key.clone()),
            None => {
                return response_failure(
                    None,
                    command_type,
                    &format!("Unknown OpenCode Go account: {id}"),
                    None,
                )
            }
        },
        None => None,
    };
    if !worker.engine.set_request_api_key_override(PROVIDER, key) {
        return response_failure(
            None,
            command_type,
            "This session cannot switch OpenCode Go accounts",
            None,
        );
    }
    let effective = if let Some(id) = account_id {
        Some(id)
    } else {
        let auth = AuthStorage::create(&worker.config.agent_dir);
        account_id_for_key(&store, stored_api_key(&auth).as_deref())
    };
    response_success(
        None,
        command_type,
        Some(json!({"effectiveAccountId": effective, "scope": "session"})),
    )
}

/// Handle the control-plane `set_opencode_go_account` command.
pub(crate) fn handle_set(
    agent_dir: &Path,
    command_id: &str,
    command_type: &str,
    action: &str,
    name: Option<&str>,
    key: Option<&str>,
    account_id: Option<&str>,
) -> DaemonResponse {
    let mut store = OpenCodeGoAccountStore::open(agent_dir);
    let mut auth = AuthStorage::create(agent_dir);
    auth.reload();
    let stored = stored_api_key(&auth);
    let result = match action {
        "add" => {
            let Some(key) = key else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "API key is required",
                    None,
                );
            };
            let Some(name) = name else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "Account name is required",
                    None,
                );
            };
            store.add(name, key).and_then(|account| {
                if stored.is_none() {
                    auth.set(
                        PROVIDER,
                        AuthCredential::ApiKey {
                            key: account.key.clone(),
                            prime_team: None,
                        },
                    );
                    if stored_api_key(&auth).as_deref() != Some(account.key.as_str()) {
                        let _ = store.remove(&account.id);
                        anyhow::bail!("Could not update auth.json");
                    }
                }
                Ok(())
            })
        }
        "importCurrent" => {
            let Some(key) = stored else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "No stored OpenCode Go API key to import",
                    None,
                );
            };
            store.import_current(name, &key).map(|_| ())
        }
        "rename" => {
            let Some(id) = account_id else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "Account id is required",
                    None,
                );
            };
            let Some(name) = name else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "Account name is required",
                    None,
                );
            };
            store.rename(id, name).map(|_| ())
        }
        "remove" => {
            let Some(id) = account_id else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "Account id is required",
                    None,
                );
            };
            store.remove(id).and_then(|removed| {
                if stored.as_deref() == Some(removed.key.as_str()) {
                    match store.accounts().first() {
                        Some(next) => {
                            auth.set(
                                PROVIDER,
                                AuthCredential::ApiKey {
                                    key: next.key.clone(),
                                    prime_team: None,
                                },
                            );
                            if stored_api_key(&auth).as_deref() != Some(next.key.as_str()) {
                                anyhow::bail!("Could not update auth.json");
                            }
                        }
                        None => {
                            auth.remove(PROVIDER);
                            if stored_api_key(&auth).is_some() {
                                anyhow::bail!("Could not clear the OpenCode Go credential");
                            }
                        }
                    }
                }
                Ok(())
            })
        }
        "setDefault" => {
            let Some(id) = account_id else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    "Account id is required",
                    None,
                );
            };
            let Some(account) = store.get(id).cloned() else {
                return response_failure(
                    Some(command_id),
                    command_type,
                    &format!("Unknown OpenCode Go account: {id}"),
                    None,
                );
            };
            let key = account.key;
            auth.set(
                PROVIDER,
                AuthCredential::ApiKey {
                    key: key.clone(),
                    prime_team: None,
                },
            );
            if stored_api_key(&auth).as_deref() != Some(key.as_str()) {
                Err(anyhow::anyhow!("Could not update auth.json"))
            } else {
                Ok(())
            }
        }
        other => {
            return response_failure(
                Some(command_id),
                command_type,
                &format!("Unknown OpenCode Go account action: {other}"),
                None,
            )
        }
    };
    match result {
        Ok(()) => {
            let data = summary_data(&store, &mut auth);
            response_success(Some(command_id), command_type, Some(data))
        }
        Err(error) => response_failure(Some(command_id), command_type, &error.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_auth(agent_dir: &Path, key: &str) {
        std::fs::write(
            agent_dir.join("auth.json"),
            json!({"opencode-go": {"type": "api_key", "key": key}}).to_string(),
        )
        .unwrap();
    }

    fn data(response: &DaemonResponse) -> &Value {
        response.data.as_ref().expect("response data")
    }

    #[test]
    fn import_add_set_default_remove_and_clear_auth() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path();
        write_auth(agent_dir, "sk-current");
        let imported = handle_set(
            agent_dir,
            "c1",
            "set_opencode_go_account",
            "importCurrent",
            None,
            None,
            None,
        );
        assert!(imported.success, "{imported:?}");
        let imported_data = data(&imported);
        let first_id = imported_data["accounts"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(imported_data["accounts"][0]["name"], "Current key");
        assert_eq!(imported_data["activeAccountId"], first_id);

        let added = handle_set(
            agent_dir,
            "c2",
            "set_opencode_go_account",
            "add",
            Some("Work"),
            Some("sk-work"),
            None,
        );
        assert!(added.success, "{added:?}");
        let added_data = data(&added);
        assert_eq!(added_data["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(added_data["activeAccountId"], first_id);
        let work_id = added_data["accounts"][1]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let defaulted = handle_set(
            agent_dir,
            "c3",
            "set_opencode_go_account",
            "setDefault",
            None,
            None,
            Some(&work_id),
        );
        assert!(defaulted.success, "{defaulted:?}");
        assert_eq!(data(&defaulted)["activeAccountId"], work_id);
        let mut auth = AuthStorage::create(agent_dir);
        auth.reload();
        assert_eq!(stored_api_key(&auth).as_deref(), Some("sk-work"));

        let removed_first = handle_set(
            agent_dir,
            "c4",
            "set_opencode_go_account",
            "remove",
            None,
            None,
            Some(&first_id),
        );
        assert!(removed_first.success, "{removed_first:?}");
        assert_eq!(
            data(&removed_first)["accounts"].as_array().unwrap().len(),
            1
        );
        auth.reload();
        assert_eq!(stored_api_key(&auth).as_deref(), Some("sk-work"));

        let removed_last = handle_set(
            agent_dir,
            "c5",
            "set_opencode_go_account",
            "remove",
            None,
            None,
            Some(&work_id),
        );
        assert!(removed_last.success, "{removed_last:?}");
        assert!(data(&removed_last)["accounts"]
            .as_array()
            .unwrap()
            .is_empty());
        auth.reload();
        assert_eq!(stored_api_key(&auth), None);
    }

    #[test]
    fn first_add_without_stored_credential_becomes_default() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path();
        let added = handle_set(
            agent_dir,
            "c1",
            "set_opencode_go_account",
            "add",
            Some("Personal"),
            Some("sk-personal"),
            None,
        );
        assert!(added.success, "{added:?}");
        let added_data = data(&added);
        assert_eq!(added_data["credentialSource"], "stored");
        assert_eq!(added_data["accounts"][0]["active"], true);
        let mut auth = AuthStorage::create(agent_dir);
        auth.reload();
        assert_eq!(stored_api_key(&auth).as_deref(), Some("sk-personal"));
    }

    #[test]
    fn import_without_stored_credential_fails() {
        let dir = tempfile::tempdir().unwrap();
        let response = handle_set(
            dir.path(),
            "c1",
            "set_opencode_go_account",
            "importCurrent",
            None,
            None,
            None,
        );
        assert!(!response.success);
        assert_eq!(
            response.error.as_deref(),
            Some("No stored OpenCode Go API key to import")
        );
    }
}
