//! `EnergyGuard` request validation & read-only power-meter capability guards.
//!
//! Separated from [`super::automation`] so automation HTTP handlers stay concise (`<= 400`
//! lines). Rejects `action_on_limit='turn_off'` on non-switchable optical grid meters
//! (`FRITZ!Smart Energy 250`) with `HTTP 400 Bad Request`.

use serde_json::{Map, Value};

use crate::core::domain_constants::{
    automation::{
        automation_defaults::ENERGY_ACTION_TURN_OFF,
        automation_identifiers::{ENERGY_GUARD, SCOPE_DEVICE, SCOPE_GLOBAL, SCOPE_GROUP},
    },
    hardware::{device_capabilities, device_types},
};
use crate::core::error::AppError;
use crate::models::automation::{AutomationScope, EnergyGuardConfig, normalize_config_payload};
use crate::models::energy_guard::merge_and_validate_energy_guard_map;
use crate::web::response::{ApiError, ApiResult};
use crate::web::state::AppState;

// =============================================================================
/// Validates `EnergyGuard` scope, config bounds, and switch relay capabilities.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) on `global` scope, non-switch target, or read-only meter `turn_off`.
pub(super) async fn validate_energy_guard_update(
    state: &AppState,
    scope: &AutomationScope,
    raw_cfg: Option<&Value>,
) -> ApiResult<()> {
    if scope.scope_type == SCOPE_GLOBAL {
        return Err(AppError::Validation(
            "EnergyGuard is only supported on 'device' or 'group' scopes (not 'global')".into(),
        )
        .into());
    }
    if scope.scope_type == SCOPE_DEVICE {
        validate_device_is_switch_type(state, &scope.scope_id).await?;
    }
    let existing = load_existing_energy_guard_cfg(state, scope).await?;
    let incoming = raw_cfg
        .and_then(|v| {
            normalize_config_payload(ENERGY_GUARD, v)
                .as_object()
                .cloned()
        })
        .unwrap_or_default();
    let merged = merge_and_validate_energy_guard_map(existing, incoming)?;
    let cfg = EnergyGuardConfig::from_validated_value(&Value::Object(merged))?;
    if cfg.action_on_limit != ENERGY_ACTION_TURN_OFF {
        return Ok(());
    }
    validate_switchable_targets(state, scope).await
}

// =============================================================================
/// Ensures `PUT /api/v1/groups/{id}` does not replace a `turn_off` group's members with read-only meters.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if `group_id` has `EnergyGuard` `turn_off` and `members` lack relays.
pub(super) async fn validate_group_energy_guard_members(
    state: &AppState,
    group_id: &str,
    members: &[String],
) -> ApiResult<()> {
    let scope = AutomationScope::parse(Some(SCOPE_GROUP), Some(group_id))?;
    let existing = load_existing_energy_guard_cfg(state, &scope).await?;
    let action = existing
        .get("action_on_limit")
        .and_then(Value::as_str)
        .unwrap_or("");
    if action == ENERGY_ACTION_TURN_OFF {
        validate_members_have_switch_relay(state, members).await?;
    }
    Ok(())
}

// =============================================================================
/// Loads existing `EnergyGuard` config map for `scope` when a request submits partial fields.
///
/// # Errors
/// Returns [`ApiError`] if SQLite fails.
async fn load_existing_energy_guard_cfg(
    state: &AppState,
    scope: &AutomationScope,
) -> ApiResult<Map<String, Value>> {
    let st = scope.scope_type.clone();
    let sid = scope.scope_id.clone();
    let existing = state
        .db
        .run_blocking(move |db| db.get_automation_config(ENERGY_GUARD, &st, &sid))
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    Ok(existing
        .and_then(|v| v.get("config").cloned())
        .and_then(|v| {
            normalize_config_payload(ENERGY_GUARD, &v)
                .as_object()
                .cloned()
        })
        .unwrap_or_default())
}

// =============================================================================
/// Rejects `EnergyGuard` on known non-switch devices (e.g. radiator thermostats or climate sensors).
async fn validate_device_is_switch_type(state: &AppState, ain: &str) -> ApiResult<()> {
    if let Some(dtype) = lookup_device_type(state, ain).await
        && dtype != device_types::SWITCH
    {
        return Err(AppError::Validation(format!(
            "Device '{ain}' has type '{dtype}'; EnergyGuard is only supported on smart switches and power meters"
        ))
        .into());
    }
    Ok(())
}

// =============================================================================
/// Rejects `action_on_limit='turn_off'` on read-only meters lacking the `"switch"` capability.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if `scope` targets only non-switchable meter(s).
async fn validate_switchable_targets(state: &AppState, scope: &AutomationScope) -> ApiResult<()> {
    if scope.scope_type == SCOPE_DEVICE && device_is_readonly_meter(state, &scope.scope_id).await {
        return Err(AppError::Validation(format!(
            "Device '{}' is a read-only power meter without switch relay; action_on_limit='turn_off' is not supported",
            scope.scope_id
        ))
        .into());
    }
    if scope.scope_type == SCOPE_GROUP {
        let members = load_group_members_list(state, &scope.scope_id).await?;
        validate_members_have_switch_relay(state, &members).await?;
    }
    Ok(())
}

// =============================================================================
/// Loads persisted member AIN strings for `group_id`.
async fn load_group_members_list(state: &AppState, group_id: &str) -> ApiResult<Vec<String>> {
    let sid = group_id.to_owned();
    state
        .db
        .run_blocking(move |db| {
            let grp = db.get_software_group(&sid)?;
            Ok(grp
                .and_then(|g| g.get("members").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect())
        })
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))
}

// =============================================================================
/// Rejects member lists whose known devices all lack `"switch"` relay capability.
async fn validate_members_have_switch_relay(state: &AppState, members: &[String]) -> ApiResult<()> {
    let (mut seen_meta, mut any_switchable) = (false, false);
    for ain in members {
        if let Some(caps) = lookup_device_capabilities(state, ain).await
            && !caps.is_empty()
        {
            seen_meta = true;
            any_switchable |= caps.iter().any(|c| c == device_capabilities::SWITCH);
        }
    }
    if seen_meta && !any_switchable {
        return Err(AppError::Validation(
            "Group contains only read-only power meters without switch relays; action_on_limit='turn_off' is not supported".into(),
        )
        .into());
    }
    Ok(())
}

// =============================================================================
/// Resolves `device_type` for `ain` from `StateRegistry` or SQLite `entities`.
async fn lookup_device_type(state: &AppState, ain: &str) -> Option<String> {
    if let Some(dev) = state.registry.get_device(ain) {
        return Some(dev.device_type);
    }
    let ain_owned = ain.to_owned();
    let res = state
        .db
        .run_blocking(move |db| match db.resolve_entity(&ain_owned) {
            Ok(ent) => Ok(Some(ent.device_type)),
            Err(AppError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        })
        .await;
    match res {
        Ok(dtype) => dtype,
        Err(err) => {
            state.logger.warning(&format!(
                "Failed querying entity type for '{ain}' during EnergyGuard check: {err}"
            ));
            None
        }
    }
}

// =============================================================================
/// Returns `true` when `ain` has known capabilities and lacks `"switch"`.
async fn device_is_readonly_meter(state: &AppState, ain: &str) -> bool {
    let Some(caps) = lookup_device_capabilities(state, ain).await else {
        return false;
    };
    !caps.is_empty() && !caps.iter().any(|c| c == device_capabilities::SWITCH)
}

// =============================================================================
/// Resolves `capabilities` for `ain` from `StateRegistry` with SQLite snapshot fallback.
async fn lookup_device_capabilities(state: &AppState, ain: &str) -> Option<Vec<String>> {
    if let Some(dev) = state.registry.get_device(ain) {
        return Some(dev.capabilities);
    }
    let ain_owned = ain.to_owned();
    match state
        .db
        .run_blocking(move |db| {
            let snap = db.get_latest_state_snapshot(&ain_owned)?;
            Ok(snap.and_then(|(s, _)| {
                s.get("capabilities").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
            }))
        })
        .await
    {
        Ok(res) => res,
        Err(err) => {
            state.logger.warning(&format!(
                "Failed querying device capabilities snapshot for '{ain}': {err}"
            ));
            None
        }
    }
}
