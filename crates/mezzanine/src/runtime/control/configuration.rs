//! Runtime control helpers for configuration and project-trust requests.
//!
//! This module owns live and persisted configuration mutation handling, config
//! reload audit records, project trust reads and mutations, and the helpers that
//! connect trusted project state back into runtime config layers. The parent
//! control module keeps request routing while this module keeps configuration
//! persistence rules out of the main control facade.

use super::{
    AuditActor, AuditRecord, ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation,
    ConfigScope, ControlPersistTarget, EventKind, MezError, Path, PathBuf, ProjectTrustStore,
    RUNTIME_CONTROL_LIVE_OVERRIDE_LAYER, Result, RuntimeSessionService, RuntimeSideEffect,
    TrustDecision, authorize_control_request, config_audit_outcome, config_audit_plan,
    config_mutation_plan_result_json, config_mutation_value_from_json, config_request_cache_key,
    config_response_advances_generation, default_trust_database_path, discover_project_root,
    dispatch_control_request_for_client_with_config,
    dispatch_control_request_for_client_with_config_and_audit, paths_equivalent,
    persist_target_from_json, plan_config_mutation, project_trust_state_filter_from_params,
    runtime_approval_policy_name, runtime_config_apply_event_payload,
    runtime_config_method_applies_to_live_service, runtime_json_rpc_error,
    runtime_json_string_field, runtime_path_under_project_root, runtime_permission_preset_name,
    runtime_project_root_param, runtime_project_trust_record_json, runtime_string_array_json,
    runtime_trust_decision_name, runtime_trust_decision_param,
    validate_control_method_params_schema,
};
use crate::runtime::persistence::RuntimeAuditWriterIdentity;
use crate::runtime::{
    RuntimePreparedConfigReload, RuntimeSnapshotControlAsyncWork,
    RuntimeSnapshotControlAsyncWorkKind,
};
use crate::security::audit::{AuditAppendReceipt, AuditAppendStatus, AuditLog};
use crate::security::project::{ProjectTrustProvenance, resolve_project_trust_provenance};
use std::fs;

/// One reload's proposed writer, not attached to the live service. Only the
/// receipt of the append made through this writer can authorize adoption.
#[derive(Debug)]
pub(crate) struct StagedAuditRestore {
    installed_writer: RuntimeAuditWriterIdentity,
    writer: AuditLog,
    receipt: AuditAppendReceipt,
    cache_key: String,
}

impl StagedAuditRestore {
    pub(crate) fn receipt(&self) -> &AuditAppendReceipt {
        &self.receipt
    }
}

impl RuntimeSessionService {
    /// Authorize before exposing an original reload response. Check at both
    /// ingress and adoption because preparation runs outside the actor.
    pub(crate) fn runtime_reload_early_reply(
        &self,
        request: &crate::control::JsonRpcRequest,
        caller: &mez_core::ids::ClientId,
    ) -> Option<String> {
        let result = authorize_control_request(&self.session, caller, request).and_then(|()| {
            let key = config_request_cache_key(request, caller).ok_or_else(|| {
                MezError::invalid_args("mutating control method requires idempotency_key")
            })?;
            self.control
                .idempotency()
                .cached_response(&key, &request.method, &request.params)
        });
        match result {
            Ok(response) => response,
            Err(error) => Some(runtime_json_rpc_error(
                &request.id,
                error.kind(),
                error.message(),
            )),
        }
    }

    /// Retain a terminal refusal for a fresh, already checked reload key.
    pub(crate) fn remember_runtime_reload_refusal(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller: &mez_core::ids::ClientId,
        error: MezError,
    ) -> String {
        let response = runtime_json_rpc_error(&request.id, error.kind(), error.message());
        if let Some(key) = config_request_cache_key(request, caller) {
            self.control.idempotency_mut().remember_response(
                key,
                request.method.clone(),
                request.params.clone(),
                response.clone(),
            );
        }
        response
    }

    /// Recognize the recovery case without changing ordinary reload handling.
    pub(crate) fn stage_required_audit_restore(
        &mut self,
        reload: &RuntimeSnapshotControlAsyncWork,
        prepared: &RuntimePreparedConfigReload,
    ) -> Result<Option<(StagedAuditRestore, RuntimeSideEffect)>> {
        let Some(refusal) = self
            .persistence
            .audit_log()
            .and_then(AuditLog::required_disabled_refusal)
        else {
            return Ok(None);
        };
        let request = &reload.request;
        let caller = &reload.caller_client_id;
        if request.method != "config/reload"
            || !prepared.audit_restore_only
            || !prepared.affected.audit
            || !self.persistence.audit_uses_adapter()
            || self.persistence.audit_writer_is_unproven()
        {
            return Err(refusal);
        }
        self.validate_required_audit_restore(reload)?;
        let Some(mut writer) = crate::runtime::config::runtime_audit_log_from_config(
            &prepared.structured,
            self.integration.config_root(),
        )?
        .filter(|writer| writer.configuration().required && writer.configuration().enabled) else {
            return Err(refusal);
        };
        let installed_writer = self.persistence.audit_writer_identity().ok_or_else(|| {
            MezError::invalid_state("required audit writer registration is missing")
        })?;
        let cache_key = config_request_cache_key(request, caller).ok_or_else(|| {
            MezError::invalid_args("mutating control method requires idempotency_key")
        })?;
        let mut record = config_audit_plan(&self.session, caller, request)
            .ok_or_else(|| MezError::invalid_state("audit restoration record is missing"))?;
        // This record is durable before any live policy change. It cannot say
        // that adoption succeeded: the original caller may since have left.
        record.outcome = "started".into();
        writer.set_defer_writes(true);
        let receipt = writer
            .append_tracked(record)?
            .and_then(|write| write.receipt)
            .ok_or_else(|| MezError::invalid_state("audit restoration receipt is missing"))?;
        let [write]: [_; 1] = writer.drain_deferred_writes().try_into().map_err(|_| {
            MezError::invalid_state("audit restoration must encode exactly one record")
        })?;
        let work = write
            .into_tracked()
            .map_err(|_| MezError::invalid_state("audit restoration write is not tracked"))?;
        if work.receipt()? != receipt {
            return Err(MezError::invalid_state("audit restoration receipt changed"));
        }
        self.control.idempotency_mut().reserve_request(
            &cache_key,
            &request.method,
            &request.params,
        )?;
        Ok(Some((
            StagedAuditRestore {
                installed_writer,
                writer,
                receipt,
                cache_key,
            },
            RuntimeSideEffect::PersistTrackedAuditLog { work },
        )))
    }

    fn validate_required_audit_restore(
        &self,
        reload: &RuntimeSnapshotControlAsyncWork,
    ) -> Result<()> {
        authorize_control_request(&self.session, &reload.caller_client_id, &reload.request)?;
        self.session.require_primary(&reload.caller_client_id)?;
        let RuntimeSnapshotControlAsyncWorkKind::ConfigReload {
            config_generation,
            layers,
            ..
        } = &reload.kind
        else {
            return Err(MezError::invalid_state(
                "audit restoration requires a reload",
            ));
        };
        if self.lifecycle_state() != crate::runtime::RuntimeLifecycleState::Running
            || self.session.config_generation != *config_generation
            || self.integration.config_layers() != layers
        {
            return Err(MezError::conflict("prepared audit restoration is stale"));
        }
        Ok(())
    }

    /// Settles the original reserved reload. A returned physical error may
    /// have changed the destination and is never grounds to replay the append.
    pub(crate) fn complete_required_audit_restore(
        &mut self,
        reload: &RuntimeSnapshotControlAsyncWork,
        prepared: RuntimePreparedConfigReload,
        staged: StagedAuditRestore,
        disposition: Result<()>,
    ) -> String {
        let result = disposition.and_then(|()| {
            if !staged.receipt.worker_joined() {
                return Err(MezError::invalid_state(
                    "audit restoration worker was not joined",
                ));
            }
            match staged.receipt.status() {
                AuditAppendStatus::Accepted => {}
                AuditAppendStatus::ReturnedFailure(error) | AuditAppendStatus::Failed(error) => {
                    return Err(error);
                }
                _ => {
                    return Err(MezError::invalid_state(
                        "audit restoration append is unproven",
                    ));
                }
            }
            self.validate_required_audit_restore(reload)?;
            if !self
                .persistence
                .audit_writer_is_current(&staged.installed_writer)
                || self.persistence.audit_writer_is_unproven()
            {
                return Err(MezError::conflict(
                    "installed audit writer changed during restoration",
                ));
            }
            // Only audit settings changed. Do not reproject unrelated live
            // subsystems, execute hooks, or rebuild the writer that made the
            // accepted append. Publish the lifecycle record before the
            // infallible in-memory installation, without yielding.
            self.append_session_lifecycle_record(
                EventKind::ConfigChanged,
                r#"{"method":"config/reload","restart_required":false,"audit_restored":true}"#,
            )?;
            self.integration.replace_config_layers(prepared.layers);
            self.set_audit_log(staged.writer);
            self.session.advance_config_generation();
            Ok(prepared.result)
        });
        let request = &reload.request;
        let response = match result {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        };
        self.control.idempotency_mut().remember_response(
            staged.cache_key,
            request.method.clone(),
            request.params.clone(),
            response.clone(),
        );
        response
    }

    /// Settles an off-actor configuration reload candidate transactionally.
    ///
    /// A candidate is accepted only when no intervening configuration change
    /// advanced the captured generation. Stale work fails closed instead of
    /// overwriting newer state, and application failures restore the previous
    /// layers before the response is cached.
    pub(super) fn complete_runtime_config_reload_async_work(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
        prepared_generation: u64,
        outcome: Result<RuntimePreparedConfigReload>,
    ) -> String {
        let Some(cache_key) = config_request_cache_key(request, caller_client_id) else {
            return runtime_json_rpc_error(
                &request.id,
                crate::error::MezErrorKind::InvalidArgs,
                "mutating control method requires idempotency_key",
            );
        };
        let audit_plan = config_audit_plan(&self.session, caller_client_id, request);
        if let Some(mut record) = audit_plan.clone() {
            record.outcome = "started".to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                return self.remember_runtime_reload_refusal(request, caller_client_id, error);
            }
        }

        let result = outcome.and_then(|prepared| {
            if self.session.config_generation != prepared_generation {
                return Err(MezError::conflict(format!(
                    "prepared configuration reload is stale: generation advanced from {prepared_generation} to {}",
                    self.session.config_generation
                )));
            }
            let RuntimePreparedConfigReload {
                layers,
                affected,
                effective,
                structured,
                result,
                ..
            } = prepared;
            let previous_layers = self.integration.config_layers().to_vec();
            let previous_permission_policy = self.permission_policy().clone();
            self.integration.replace_config_layers(layers);
            let report = match self.project_prepared_runtime_config(effective, structured, affected) {
                Ok(report) => report,
                Err(error) => {
                    self.integration.replace_config_layers(previous_layers);
                    let _ = self.restore_runtime_config_layers_without_catalog_freeze();
                    return Err(error);
                }
            };
            self.session.advance_config_generation();
            let payload = runtime_config_apply_event_payload(&request.method, &report);
            self.append_lifecycle_event(EventKind::ConfigChanged, payload)?;
            self.append_config_reload_permission_audits(
                caller_client_id,
                &previous_permission_policy,
            )?;
            self.reconcile_pending_agent_approvals_after_permission_change(
                Some(caller_client_id),
                &previous_permission_policy,
                &request.method,
            )?;
            if affected.agents {
                self.release_ready_agent_work_after_config_apply();
            }
            Ok(result)
        });
        let mut response = match result {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        };
        if let Some(mut record) = audit_plan {
            record.outcome = config_audit_outcome(&response).to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                // The reload may already have installed its layers. Cache
                // the refusal the caller actually saw, not a success or a
                // new opportunity to apply that request to different bytes.
                response = runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        }
        self.control.idempotency_mut().remember_response(
            cache_key,
            request.method.clone(),
            request.params.clone(),
            response.clone(),
        );
        response
    }

    /// Runs the dispatch runtime config request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_config_request(
        &mut self,
        body: &str,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> String {
        if let Some(response) =
            self.dispatch_runtime_live_config_mutation_request(request, caller_client_id)
        {
            return response;
        }
        if let Some(response) =
            self.dispatch_runtime_deferred_config_file_mutation_request(request, caller_client_id)
        {
            return response;
        }
        if let Err(error) = self.validate_runtime_config_disk_persist_target(request) {
            return runtime_json_rpc_error(&request.id, error.kind(), error.message());
        }
        let response = if let Some(audit_log) = self.persistence.audit_log_mut() {
            dispatch_control_request_for_client_with_config_and_audit(
                body,
                &mut self.session,
                caller_client_id,
                self.integration.config_layers(),
                self.control.idempotency_mut(),
                audit_log,
            )
        } else {
            dispatch_control_request_for_client_with_config(
                body,
                &mut self.session,
                caller_client_id,
                self.integration.config_layers(),
                self.control.idempotency_mut(),
            )
        };
        if config_response_advances_generation(&request.method, &response)
            && runtime_config_method_applies_to_live_service(&request.method)
        {
            let previous_permission_policy = self.permission_policy().clone();
            match self.reload_config_layers_from_disk() {
                Ok(report) => {
                    let payload = runtime_config_apply_event_payload(&request.method, &report);
                    if let Err(error) =
                        self.append_lifecycle_event(EventKind::ConfigChanged, payload)
                    {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                    if let Err(error) = self.append_config_reload_permission_audits(
                        caller_client_id,
                        &previous_permission_policy,
                    ) {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                    if let Err(error) = self
                        .reconcile_pending_agent_approvals_after_permission_change(
                            Some(caller_client_id),
                            &previous_permission_policy,
                            &request.method,
                        )
                    {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                }
                Err(error) => {
                    return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                }
            }
        }
        response
    }

    /// Runs the validate runtime config disk persist target operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn validate_runtime_config_disk_persist_target(
        &self,
        request: &crate::control::JsonRpcRequest,
    ) -> Result<()> {
        if !matches!(request.method.as_str(), "config/set" | "config/unset") {
            return Ok(());
        }
        let Some(params) = request.params.as_deref() else {
            return Ok(());
        };
        let Some(target) = persist_target_from_json(params)? else {
            return Ok(());
        };
        match target.scope {
            ConfigScope::LiveOverride => Ok(()),
            ConfigScope::Primary => self.validate_runtime_user_config_persist_target(&target),
            ConfigScope::ProjectOverlay => {
                self.validate_runtime_project_config_persist_target(&target)
            }
        }
    }

    /// Runs the validate runtime user config persist target operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn validate_runtime_user_config_persist_target(
        &self,
        target: &ControlPersistTarget,
    ) -> Result<()> {
        let Some(path) = target.path.as_ref() else {
            return Ok(());
        };
        if self.integration.config_layers().iter().any(|layer| {
            layer.scope == ConfigScope::Primary
                && layer
                    .path
                    .as_ref()
                    .is_some_and(|layer_path| paths_equivalent(layer_path, path))
        }) {
            return Ok(());
        }
        if self
            .integration
            .config_root()
            .is_some_and(|root| runtime_path_under_project_root(path, root))
        {
            return Ok(());
        }
        Err(MezError::invalid_args(format!(
            "user config persistence target {} must be under the configured user-private config root",
            path.display()
        )))
    }

    /// Runs the validate runtime project config persist target operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn validate_runtime_project_config_persist_target(
        &self,
        target: &ControlPersistTarget,
    ) -> Result<()> {
        let Some(path) = target.path.as_ref() else {
            return Ok(());
        };
        let Some(store) = self.integration.project_trust_store() else {
            return Err(MezError::conflict(
                "project config persistence is blocked until project trust is available",
            ));
        };
        let target_directory = path.parent().unwrap_or(path.as_path());
        match resolve_project_trust_provenance(store, target_directory) {
            ProjectTrustProvenance::TrustedRoot(_) => Ok(()),
            ProjectTrustProvenance::NegativeDecision { .. } => Err(MezError::forbidden(
                "project config persistence requires a trusted project root",
            )),
            ProjectTrustProvenance::PendingDecision { .. } | ProjectTrustProvenance::NoDecision => {
                let project_root = path
                    .parent()
                    .map(discover_project_root)
                    .unwrap_or_else(|| discover_project_root(path));
                Err(MezError::conflict(format!(
                    "project config persistence for {} is blocked until project trust is decided",
                    project_root.display()
                )))
            }
        }
    }

    /// Runs the dispatch runtime live config mutation request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_live_config_mutation_request(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> Option<String> {
        if !matches!(request.method.as_str(), "config/set" | "config/unset") {
            return None;
        }
        if let Err(error) = authorize_control_request(&self.session, caller_client_id, request) {
            return Some(runtime_json_rpc_error(
                &request.id,
                error.kind(),
                error.message(),
            ));
        }
        let params = request.params.as_deref()?;
        let target = match persist_target_from_json(params) {
            Ok(Some(target)) if target.scope == ConfigScope::LiveOverride => target,
            Ok(Some(_)) => return None,
            Ok(None) => ControlPersistTarget {
                scope: ConfigScope::LiveOverride,
                scope_name: "live".to_string(),
                path: None,
            },
            Err(error) => {
                return Some(runtime_json_rpc_error(
                    &request.id,
                    error.kind(),
                    error.message(),
                ));
            }
        };
        Some(self.dispatch_runtime_live_config_mutation_response(
            request,
            caller_client_id,
            params,
            target,
        ))
    }

    /// Runs the dispatch runtime deferred config file mutation request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_deferred_config_file_mutation_request(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> Option<String> {
        if !self.persistence.config_uses_adapter() {
            return None;
        }
        if !matches!(request.method.as_str(), "config/set" | "config/unset") {
            return None;
        }
        let params = request.params.as_deref()?;
        let target = match persist_target_from_json(params) {
            Ok(Some(target))
                if matches!(
                    target.scope,
                    ConfigScope::Primary | ConfigScope::ProjectOverlay
                ) =>
            {
                target
            }
            Ok(_) => return None,
            Err(error) => {
                return Some(runtime_json_rpc_error(
                    &request.id,
                    error.kind(),
                    error.message(),
                ));
            }
        };
        Some(
            self.dispatch_runtime_deferred_config_file_mutation_response(
                request,
                caller_client_id,
                params,
                target,
            ),
        )
    }

    /// Runs the dispatch runtime live config mutation response operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_live_config_mutation_response(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
        target: ControlPersistTarget,
    ) -> String {
        if let Err(error) = validate_control_method_params_schema(request) {
            return runtime_json_rpc_error(&request.id, error.kind(), error.message());
        }
        let idempotency_key = match runtime_json_string_field(params, "idempotency_key") {
            Some(value) => value,
            None => {
                return runtime_json_rpc_error(
                    &request.id,
                    crate::error::MezErrorKind::InvalidArgs,
                    "mutating control method requires idempotency_key",
                );
            }
        };
        let cache_key = format!("{caller_client_id}:{idempotency_key}");
        let audit_plan = config_audit_plan(&self.session, caller_client_id, request);
        if let Some(mut record) = audit_plan.clone() {
            record.outcome = "started".to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                return runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        }
        match self.control.idempotency_mut().cached_response(
            &cache_key,
            &request.method,
            &request.params,
        ) {
            Ok(Some(response)) => {
                if let Some(mut record) = audit_plan {
                    record.outcome = config_audit_outcome(&response).to_string();
                    if let Err(error) = self.append_runtime_config_audit_record(record) {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                }
                return response;
            }
            Ok(None) => {}
            Err(error) => {
                let response = runtime_json_rpc_error(&request.id, error.kind(), error.message());
                if let Some(mut record) = audit_plan {
                    record.outcome = config_audit_outcome(&response).to_string();
                    if let Err(error) = self.append_runtime_config_audit_record(record) {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                }
                return response;
            }
        }

        let response = match self.dispatch_runtime_live_config_mutation_result(
            request.method.as_str(),
            caller_client_id,
            params,
            &target,
        ) {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        };
        if let Some(mut record) = audit_plan {
            record.outcome = config_audit_outcome(&response).to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                return runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        }
        if config_response_advances_generation(&request.method, &response) {
            self.session.advance_config_generation();
        }
        self.control.idempotency_mut().remember_response(
            cache_key,
            request.method.clone(),
            request.params.clone(),
            response.clone(),
        );
        response
    }

    /// Runs the dispatch runtime deferred config file mutation response operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_deferred_config_file_mutation_response(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
        target: ControlPersistTarget,
    ) -> String {
        if let Err(error) = validate_control_method_params_schema(request) {
            return runtime_json_rpc_error(&request.id, error.kind(), error.message());
        }
        if let Err(error) = authorize_control_request(&self.session, caller_client_id, request) {
            return runtime_json_rpc_error(&request.id, error.kind(), error.message());
        }
        if let Err(error) = self.validate_runtime_config_disk_persist_target(request) {
            return runtime_json_rpc_error(&request.id, error.kind(), error.message());
        }
        let Some(cache_key) = config_request_cache_key(request, caller_client_id) else {
            return runtime_json_rpc_error(
                &request.id,
                crate::error::MezErrorKind::InvalidArgs,
                "mutating control method requires idempotency_key",
            );
        };
        let audit_plan = config_audit_plan(&self.session, caller_client_id, request);
        if let Some(mut record) = audit_plan.clone() {
            record.outcome = "started".to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                return runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        }
        match self.control.idempotency_mut().cached_response(
            &cache_key,
            &request.method,
            &request.params,
        ) {
            Ok(Some(response)) => {
                if let Some(mut record) = audit_plan {
                    record.outcome = config_audit_outcome(&response).to_string();
                    if let Err(error) = self.append_runtime_config_audit_record(record) {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                }
                return response;
            }
            Ok(None) => {}
            Err(error) => {
                let response = runtime_json_rpc_error(&request.id, error.kind(), error.message());
                if let Some(mut record) = audit_plan {
                    record.outcome = config_audit_outcome(&response).to_string();
                    if let Err(error) = self.append_runtime_config_audit_record(record) {
                        return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                    }
                }
                return response;
            }
        }

        let response = match self.dispatch_runtime_deferred_config_file_mutation_result(
            request.method.as_str(),
            caller_client_id,
            params,
            &target,
        ) {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        };
        if let Some(mut record) = audit_plan {
            record.outcome = config_audit_outcome(&response).to_string();
            if let Err(error) = self.append_runtime_config_audit_record(record) {
                return runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        }
        if config_response_advances_generation(&request.method, &response) {
            self.session.advance_config_generation();
        }
        self.control.idempotency_mut().remember_response(
            cache_key,
            request.method.clone(),
            request.params.clone(),
            response.clone(),
        );
        response
    }

    /// Runs the dispatch runtime live config mutation result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_live_config_mutation_result(
        &mut self,
        method: &str,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
        target: &ControlPersistTarget,
    ) -> Result<String> {
        let path = runtime_json_string_field(params, "path")
            .ok_or_else(|| MezError::invalid_args(format!("{method} requires path")))?;
        let operation = if method == "config/set" {
            ConfigMutationOperation::Set(config_mutation_value_from_json(params)?)
        } else {
            ConfigMutationOperation::Unset
        };
        let mutation = ConfigMutation { path, operation };
        let current_text = self
            .integration
            .config_layers()
            .iter()
            .find(|layer| {
                layer.name == RUNTIME_CONTROL_LIVE_OVERRIDE_LAYER
                    && layer.scope == ConfigScope::LiveOverride
            })
            .map(|layer| layer.text.as_str())
            .unwrap_or("");
        let plan = plan_config_mutation(
            ConfigFormat::Toml,
            current_text,
            ConfigScope::LiveOverride,
            mutation,
        )?;
        if plan.changed {
            let previous_layers = self.integration.config_layers().to_vec();
            let previous_permission_policy = self.permission_policy().clone();
            self.store_runtime_control_live_override_plan(&plan.text);
            match self.apply_runtime_config_layers() {
                Ok(report) => {
                    let payload = runtime_config_apply_event_payload(method, &report);
                    self.append_lifecycle_event(EventKind::ConfigChanged, payload)?;
                    self.append_config_reload_permission_audits(
                        caller_client_id,
                        &previous_permission_policy,
                    )?;
                    self.reconcile_pending_agent_approvals_after_permission_change(
                        Some(caller_client_id),
                        &previous_permission_policy,
                        method,
                    )?;
                }
                Err(error) => {
                    self.integration.replace_config_layers(previous_layers);
                    let _ = self.restore_runtime_config_layers_without_catalog_freeze();
                    return Err(error);
                }
            }
        }
        Ok(config_mutation_plan_result_json(&plan, target, false))
    }

    /// Runs the dispatch runtime deferred config file mutation result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn dispatch_runtime_deferred_config_file_mutation_result(
        &mut self,
        method: &str,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
        target: &ControlPersistTarget,
    ) -> Result<String> {
        let path = runtime_json_string_field(params, "path")
            .ok_or_else(|| MezError::invalid_args(format!("{method} requires path")))?;
        let operation = if method == "config/set" {
            ConfigMutationOperation::Set(config_mutation_value_from_json(params)?)
        } else {
            ConfigMutationOperation::Unset
        };
        let mutation = ConfigMutation { path, operation };
        let target_path = target.path.as_ref().ok_or_else(|| {
            MezError::invalid_args(format!(
                "{} persistence requires a supported persist.path",
                target.scope_name
            ))
        })?;
        let format = ConfigFormat::from_path(target_path)?;
        let current_text = self.config_file_text_for_update(target_path, target.scope)?;
        let plan = plan_config_mutation(format, &current_text, target.scope, mutation)?;
        if plan.changed {
            let previous_layers = self.integration.config_layers().to_vec();
            let previous_permission_policy = self.permission_policy().clone();
            self.store_runtime_config_file_plan(
                target_path.clone(),
                plan.format,
                plan.scope,
                &plan.text,
            );
            match self.apply_runtime_config_layers() {
                Ok(report) => {
                    let payload = runtime_config_apply_event_payload(method, &report);
                    self.append_lifecycle_event(EventKind::ConfigChanged, payload)?;
                    self.append_config_reload_permission_audits(
                        caller_client_id,
                        &previous_permission_policy,
                    )?;
                    self.reconcile_pending_agent_approvals_after_permission_change(
                        Some(caller_client_id),
                        &previous_permission_policy,
                        method,
                    )?;
                    let persistence_target = match plan.scope {
                        ConfigScope::Primary | ConfigScope::LiveOverride => {
                            crate::runtime::PersistenceTarget::Config
                        }
                        ConfigScope::ProjectOverlay => {
                            crate::runtime::PersistenceTarget::ProjectConfig
                        }
                    };
                    self.persistence.queue_config(RuntimeSideEffect::Persist {
                        target: persistence_target,
                        path: target_path.clone(),
                        bytes: plan.text.clone().into_bytes(),
                        mode: crate::runtime::PersistenceWriteMode::Replace,
                    });
                }
                Err(error) => {
                    self.integration.replace_config_layers(previous_layers);
                    let _ = self.restore_runtime_config_layers_without_catalog_freeze();
                    return Err(error);
                }
            }
        }
        Ok(config_mutation_plan_result_json(&plan, target, true))
    }

    /// Runs the store runtime control live override plan operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn store_runtime_control_live_override_plan(&mut self, text: &str) {
        if let Some(layer) = self
            .integration
            .config_layers_mut()
            .iter_mut()
            .find(|layer| {
                layer.name == RUNTIME_CONTROL_LIVE_OVERRIDE_LAYER
                    && layer.scope == ConfigScope::LiveOverride
            })
        {
            layer.text = text.to_string();
        } else {
            self.integration.config_layers_mut().push(ConfigLayer {
                name: RUNTIME_CONTROL_LIVE_OVERRIDE_LAYER.to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::LiveOverride,
                trusted: true,
                text: text.to_string(),
            });
        }
    }

    /// Runs the config file text for update operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn config_file_text_for_update(&self, path: &Path, scope: ConfigScope) -> Result<String> {
        if let Some(text) = self.integration.config_layers().iter().find_map(|layer| {
            (layer.scope == scope
                && layer
                    .path
                    .as_ref()
                    .is_some_and(|layer_path| paths_equivalent(layer_path, path)))
            .then_some(layer.text.clone())
        }) {
            return Ok(text);
        }
        Ok(fs::read_to_string(path)?)
    }

    /// Runs the store runtime config file plan operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn store_runtime_config_file_plan(
        &mut self,
        path: PathBuf,
        format: ConfigFormat,
        scope: ConfigScope,
        text: &str,
    ) {
        let trusted = scope != ConfigScope::ProjectOverlay
            || path.parent().is_some_and(|directory| {
                self.integration.project_trust_store().is_some_and(|store| {
                    matches!(
                        resolve_project_trust_provenance(store, directory),
                        ProjectTrustProvenance::TrustedRoot(_)
                    )
                })
            });
        if let Some(layer) = self
            .integration
            .config_layers_mut()
            .iter_mut()
            .find(|layer| {
                layer.scope == scope
                    && layer
                        .path
                        .as_ref()
                        .is_some_and(|layer_path| paths_equivalent(layer_path, &path))
            })
        {
            layer.format = format;
            layer.trusted = trusted;
            layer.text = text.to_string();
        } else {
            self.integration.config_layers_mut().push(ConfigLayer {
                name: match scope {
                    ConfigScope::Primary => "primary",
                    ConfigScope::ProjectOverlay => "project",
                    ConfigScope::LiveOverride => RUNTIME_CONTROL_LIVE_OVERRIDE_LAYER,
                }
                .to_string(),
                path: Some(path),
                format,
                scope,
                trusted,
                text: text.to_string(),
            });
        }
    }

    /// Runs the append runtime config audit record operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn append_runtime_config_audit_record(&mut self, record: AuditRecord) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        audit_log.append(record.sanitized())?;
        Ok(())
    }

    /// Runs the append config reload permission audits operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn append_config_reload_permission_audits(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        previous: &mez_agent::permissions::PermissionPolicy,
    ) -> Result<()> {
        if self.persistence.audit_log().is_none() {
            return Ok(());
        }
        if previous.preset != self.permission_policy().preset {
            self.append_config_reload_permission_audit(
                caller_client_id,
                "permissions.preset",
                runtime_permission_preset_name(self.permission_policy().preset),
            )?;
        }
        if previous.approval_policy != self.permission_policy().approval_policy {
            self.append_config_reload_permission_audit(
                caller_client_id,
                "permissions.approval_policy",
                runtime_approval_policy_name(self.permission_policy().approval_policy),
            )?;
        }
        if previous.approval_bypass() != self.permission_policy().approval_bypass() {
            self.append_config_reload_permission_audit(
                caller_client_id,
                "permissions.bypass_mode",
                if self.permission_policy().approval_bypass() {
                    "enabled"
                } else {
                    "disabled"
                },
            )?;
        }
        if previous.rules() != self.permission_policy().rules() {
            self.append_config_reload_permission_audit(
                caller_client_id,
                "permissions.command_rules",
                "updated",
            )?;
        }
        Ok(())
    }

    /// Runs the append config reload permission audit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn append_config_reload_permission_audit(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        permission_id: &str,
        decision: &str,
    ) -> Result<()> {
        let policy_mode =
            runtime_permission_preset_name(self.permission_policy().preset).to_string();
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let record = AuditRecord::permission_decision(
            self.session.id.to_string(),
            AuditActor {
                kind: "client".to_string(),
                id: caller_client_id.as_str().to_string(),
            },
            permission_id.to_string(),
            "config_reload".to_string(),
            decision.to_string(),
            policy_mode,
            "changed".to_string(),
        );
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the dispatch runtime project trust request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_project_trust_request(
        &mut self,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> String {
        let result = validate_control_method_params_schema(request).and_then(|()| {
            self.dispatch_runtime_project_trust_result(
                request.method.as_str(),
                caller_client_id,
                request.params.as_deref().unwrap_or("{}"),
            )
        });
        match result {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        }
    }

    /// Runs the dispatch runtime project trust result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_project_trust_result(
        &mut self,
        method: &str,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        if !self.session.is_attached_primary(caller_client_id) {
            return Err(MezError::forbidden(
                "project trust methods require an attached primary client",
            ));
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        match method {
            "project/trust/list" => {
                let state = project_trust_state_filter_from_params(
                    Some(params),
                    "project/trust/list params",
                )?;
                let store = self.runtime_project_trust_store()?;
                let projects = store
                    .records()
                    .filter(|record| state.is_none_or(|state| record.state == state))
                    .map(|record| {
                        runtime_project_trust_record_json(record, self.integration.config_layers())
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                Ok(format!(r#"{{"projects":[{projects}]}}"#))
            }
            "project/trust/inspect" => {
                let root = runtime_project_root_param(params, "project/trust/inspect")?;
                let store = self.runtime_project_trust_store()?;
                let record = store.get(&root).ok_or_else(|| {
                    MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "project trust record not found",
                    )
                })?;
                Ok(format!(
                    r#"{{"project":{}}}"#,
                    runtime_project_trust_record_json(record, self.integration.config_layers())
                ))
            }
            _ => Err(MezError::invalid_state(
                "runtime project trust method was filtered incorrectly",
            )),
        }
    }

    /// Runs the dispatch runtime project trust mutation operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_project_trust_mutation(
        &mut self,
        method: &str,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        if !self.session.is_attached_primary(caller_client_id) {
            return Err(MezError::forbidden(
                "project trust mutations require an attached primary client",
            ));
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let project_root = runtime_project_root_param(params, method)?;
        let decision = if method == "project/trust/revoke" {
            TrustDecision::Revoked
        } else {
            runtime_trust_decision_param(params)?
        };
        self.begin_retained_steering_trust_publication(&project_root);
        let publication = self.publish_runtime_project_trust_mutation(
            method,
            caller_client_id,
            &project_root,
            decision,
        );
        if let Err(error) = &publication {
            self.fence_failed_retained_trust_publication(&project_root, error);
        }
        publication
    }

    fn publish_runtime_project_trust_mutation(
        &mut self,
        method: &str,
        caller_client_id: &mez_core::ids::ClientId,
        project_root: &Path,
        decision: TrustDecision,
    ) -> Result<String> {
        let database_path = self
            .integration
            .project_trust_database_path()
            .map(Path::to_path_buf)
            .or_else(|| {
                self.integration
                    .config_root()
                    .map(default_trust_database_path)
            });
        if self.integration.project_trust_database_path().is_none() {
            self.integration
                .set_project_trust_database_path(database_path.clone());
        }
        let changed_layers = if let Some(path) = database_path.as_ref() {
            let client_id = caller_client_id.to_string();
            let snapshot = ProjectTrustStore::update_file(path, |store| {
                store.decide_with_client(
                    project_root.to_path_buf(),
                    decision,
                    None,
                    Some(client_id),
                )
            })?;
            self.reconcile_project_trust_snapshot(snapshot)?
                .unwrap_or_default()
        } else {
            self.runtime_project_trust_store_mut()?.decide_with_client(
                project_root.to_path_buf(),
                decision,
                None,
                Some(caller_client_id.to_string()),
            )?;
            self.integration.set_project_trust_revision(None);
            self.integration
                .clear_project_trust_root_announcement(project_root);
            self.session.advance_config_generation();
            self.reconcile_project_overlay_trust()
        };
        let record = self
            .runtime_project_trust_store()?
            .get(project_root)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("project trust record was not retained"))?;
        self.integration
            .clear_project_trust_root_announcement(project_root);
        let report = self.apply_project_trust_config()?;
        if database_path.is_none()
            && decision != TrustDecision::Trusted
            && let Some(config_root) = self.integration.config_root()
        {
            let _ =
                crate::security::sandbox::remove_bubblewrap_managed_home(config_root, project_root);
        }
        self.append_lifecycle_event(
            EventKind::ConfigChanged,
            runtime_config_apply_event_payload(method, &report),
        )?;
        let audit_receipt = if let Some(audit_log) = self.persistence.audit_log_mut() {
            let operation = method.replace('/', "_");
            let record = AuditRecord::config_change(
                self.session.id.to_string(),
                AuditActor {
                    kind: "client".to_string(),
                    id: caller_client_id.to_string(),
                },
                "project_trust",
                project_root.to_string_lossy().to_string(),
                operation,
                "applied",
            )
            .with_metadata("decision", runtime_trust_decision_name(decision))
            .with_metadata("project_root", project_root.to_string_lossy().to_string());
            audit_log
                .append_tracked(record)?
                .and_then(|write| write.receipt)
        } else {
            None
        };
        if decision == TrustDecision::Trusted {
            self.publish_retained_steering_trust_wake(project_root, audit_receipt)?;
        } else {
            self.fence_failed_retained_trust_publication(
                project_root,
                &MezError::forbidden("project trust was denied or revoked"),
            );
        }
        Ok(format!(
            r#"{{"project":{},"changed_layers":{},"config":{}}}"#,
            runtime_project_trust_record_json(&record, self.integration.config_layers()),
            runtime_string_array_json(&changed_layers),
            runtime_config_apply_event_payload(method, &report)
        ))
    }

    /// Runs the runtime project trust store operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn runtime_project_trust_store(&self) -> Result<&ProjectTrustStore> {
        self.integration
            .project_trust_store()
            .ok_or_else(|| MezError::invalid_state("runtime project trust store is not configured"))
    }

    /// Runs the runtime project trust store mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn runtime_project_trust_store_mut(&mut self) -> Result<&mut ProjectTrustStore> {
        self.integration
            .project_trust_store_mut()
            .ok_or_else(|| MezError::invalid_state("runtime project trust store is not configured"))
    }
}
