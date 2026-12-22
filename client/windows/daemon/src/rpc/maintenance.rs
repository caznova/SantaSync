use super::*;
use ssync_writer::WriterTransport;

fn gc_sweep_outcome_json(outcome: ssync_core::GcSweepOutcome) -> Value {
    match outcome {
        ssync_core::GcSweepOutcome::Unsupported => json!({"outcome":"unsupported"}),
        ssync_core::GcSweepOutcome::NotCurrent => json!({"outcome":"not_current"}),
        ssync_core::GcSweepOutcome::NotSweepable {
            plan,
            manifest_digest,
            reason,
            not_before,
            candidate_count,
            candidate_bytes,
        } => json!({
            "outcome":"not_sweepable",
            "plan":plan,
            "manifest_digest":manifest_digest,
            "reason":reason,
            "not_before":not_before,
            "candidate_count":candidate_count,
            "candidate_bytes":candidate_bytes,
        }),
        ssync_core::GcSweepOutcome::Swept(r) => json!({
            "outcome":"swept",
            "plan":r.plan,
            "manifest_digest":r.manifest_digest,
            "request_id":r.request_id,
            "etag":r.etag,
            "head":r.head,
            "declared_ids":r.declared_ids,
            "reclaimed_ids":r.reclaimed_ids,
            "reclaimed_bytes":r.reclaimed_bytes,
        }),
    }
}

fn gc_inspection(inspection: ssync_core::GcInspection) -> Result<Value> {
    Ok(match inspection {
        ssync_core::GcInspection::Done(report) => json!({
            "declared_ids":report.declared_ids,"pages":report.pages,"digest":report.digest,
            "candidate_count":report.candidate_count,"sweepable":report.status.sweepable,
            "plan":report.plan,"state":report.state,"head":report.head,
            "candidate_bytes":report.candidate_bytes,"candidates_truncated":report.candidates_truncated,
            "candidates":report.candidates.iter().map(|c|json!({"id":c.id,"bytes":c.bytes})).collect::<Vec<_>>(),
            "reason":report.status.reason,"marked_ids":report.status.marked_ids,"epoch":report.status.epoch,
            "expires_at":report.status.expires_at,"not_before":report.status.not_before,"manifest_digest":report.status.manifest_digest,
        }),
        ssync_core::GcInspection::NotCurrent => json!({"outcome":"not_current"}),
        ssync_core::GcInspection::Unsupported => json!({"outcome":"unsupported"}),
    })
}

pub(crate) const GC_ACTIONS_VERSION: u64 = 1;
const GC_MISMATCH_RECOVERY_VERSION: u64 = 1;
fn gc_snapshot_json(s: &ssync_core::GcPendingSnapshot) -> Value {
    json!({"scope":s.scope,"generation":s.generation,"manifest":s.manifest,"request_id":s.request_id,"head":s.head})
}

fn gc_snapshot(p: &Value) -> Result<ssync_core::GcPendingSnapshot> {
    let text = |k| explorer::required(p, k).map(str::to_owned);
    Ok(ssync_core::GcPendingSnapshot {
        scope: text("scope")?,
        generation: text("generation")?,
        manifest: text("manifest")?,
        request_id: text("request_id")?,
        head: p.get("head").and_then(Value::as_u64).ok_or_else(invalid)?,
    })
}
fn gc_mismatch_json(r: ssync_core::GcMismatchedRecord) -> Value {
    json!({
        "scope":r.scope,"generation":r.generation,"manifest":r.manifest,
        "request_id":r.request_id,"head":r.head,"recorded_vault_etag":r.recorded_vault_etag,
        "current_vault_etag":r.current_vault_etag,"fingerprint":r.fingerprint,"confirmation":r.confirmation,
    })
}
fn gc_mismatch(p: &Value) -> Result<ssync_core::GcMismatchedRecord> {
    let s = gc_snapshot(p)?;
    let text = |k| explorer::required(p, k).map(str::to_owned);
    Ok(ssync_core::GcMismatchedRecord {
        scope: s.scope,
        generation: s.generation,
        manifest: s.manifest,
        request_id: s.request_id,
        head: s.head,
        recorded_vault_etag: text("recorded_vault_etag")?,
        current_vault_etag: text("current_vault_etag")?,
        fingerprint: text("fingerprint")?,
        confirmation: text("confirmation")?,
    })
}
impl Daemon {
    pub(super) fn maintenance(&self, method: &str, p: &Value) -> Result<Value> {
        let v = &self.state.vault;
        match method {
            "storage_features" => {
                let f = self.state.vault.storage_features()?;
                Ok(match f {
                    None => json!({"supported":false}),
                    Some(f) => {
                        json!({"supported":true,"checkpoint":f.checkpoint,"max_checkpoint_bytes":f.max_checkpoint_bytes,"gc":f.gc.map(|m|m.to_string()),"gc_sweep":matches!(f.gc, Some(ssync_core::GcMode::Sweep))})
                    }
                })
            }
            "checkpoint_publish" | "publish_checkpoint" => {
                let outcome = self.state.vault.publish_checkpoint()?;
                Ok(match outcome {
                    ssync_core::PublishOutcome::Published { seq, .. } => {
                        json!({"outcome":"published","seq":seq})
                    }
                    ssync_core::PublishOutcome::Superseded { seq } => {
                        json!({"outcome":"superseded","seq":seq})
                    }
                    other => json!({"outcome":match other {
                        ssync_core::PublishOutcome::Unsupported => "unsupported",
                        ssync_core::PublishOutcome::Empty => "empty",
                        ssync_core::PublishOutcome::NotCurrent => "not_current",
                        ssync_core::PublishOutcome::Unverified => "unverified",
                        ssync_core::PublishOutcome::Diverged => "diverged",
                        ssync_core::PublishOutcome::TooLarge => "too_large",
                        ssync_core::PublishOutcome::Unresolved => "unresolved",
                        _ => unreachable!(),
                    }}),
                })
            }
            "gc_live_preview" => {
                let preview = self.state.vault.gc_live_preview()?;
                Ok(json!({"live_ids":preview.live_ids,"cursor":preview.cursor}))
            }

            "gc_capabilities" => Ok(json!({
                "version": GC_ACTIONS_VERSION,
                "fresh_declare": true,
                "exact_discard": true,
                "cancellable_declare": true,
                "mismatch_recovery_version": GC_MISMATCH_RECOVERY_VERSION,
                "physical_sweep": true,
                "local_compaction": true,
            })),
            "compact_local_store" => {
                self.unlocked()?;
                let r = v.compact_local_store()?;
                Ok(json!({
                    "bytes_before": r.bytes_before,
                    "bytes_after": r.bytes_after,
                    "reclaimed_bytes": r.reclaimed_bytes,
                    "pruned_frames": r.pruned_frames,
                }))
            }
            "gc_declare_for_sweep" => {
                self.unlocked()?;
                gc_inspection(v.gc_declare_for_sweep()?)
            }
            "gc_sweep_plan" => {
                self.unlocked()?;
                let plan_id = explorer::required(p, "plan")?;
                let manifest_digest = explorer::required(p, "manifest_digest")?;
                let request_id = p.get("request_id").and_then(Value::as_str);
                Ok(gc_sweep_outcome_json(v.gc_sweep_plan(
                    plan_id,
                    manifest_digest,
                    request_id,
                )?))
            }
            "gc_declare_and_sweep" => {
                self.unlocked()?;
                Ok(gc_sweep_outcome_json(v.gc_declare_and_sweep()?))
            }

            "gc_declare" | "gc_declare_fresh" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;

                if v.gc_declare_pending()?.is_some() {
                    return Err(SsyncError::Conflict(
                        "a GC declaration is pending; retry or forget it first".into(),
                    )
                    .into());
                }
                let result = v.gc_declare_cancellable(&cancel);

                check_cancel(&cancel)?;
                gc_inspection(result?)
            }

            "gc_declare_pending" => {
                self.unlocked()?;
                Ok(json!({"pending":v.gc_declare_pending()?.as_ref().map(gc_snapshot_json)}))
            }

            "gc_declare_inspect_mismatch_v1" => {
                self.unlocked()?;
                Ok(json!({"record":v.gc_declare_mismatched()?.map(gc_mismatch_json)}))
            }
            "gc_declare_recover_mismatch_v1" => {
                self.unlocked()?;
                let record = gc_mismatch(p)?;
                let confirmation = record.confirmation.clone();
                v.gc_declare_recover_mismatched(record, &confirmation)?;
                Ok(json!({"recovered":true}))
            }
            "gc_declare_retry" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;
                check_cancel(&cancel)?;
                let expected = gc_snapshot(p)?;
                let result = v.gc_declare_retry_if_current_cancellable(expected, &cancel);

                check_cancel(&cancel)?;
                gc_inspection(result?)
            }
            "gc_declare_forget" => {
                self.unlocked()?;
                let expected = gc_snapshot(p)?;
                v.gc_declare_forget_if_current(expected)?;
                Ok(json!({"forgotten":true}))
            }

            "gc_declare_discard" | "gc_declare_discard_exact" => {
                self.unlocked()?;
                const FIELDS: [&str; 5] = ["scope", "generation", "manifest", "request_id", "head"];
                let named = method == "gc_declare_discard_exact"
                    || FIELDS.iter().any(|k| p.get(*k).is_some());
                if named {
                    v.gc_declare_discard_if_current(gc_snapshot(p)?)?;
                } else if v.gc_declare_pending()?.is_some() {
                    return Err(SsyncError::Conflict(
                        "GC discard does not name the pending declaration".into(),
                    )
                    .into());
                }
                Ok(json!({"discarded":true}))
            }
            "server_stats" => self.server_stats(),
            "managed_sweep_pending"
            | "managed_sweep_preview"
            | "managed_sweep_confirm"
            | "managed_sweep_cancel" => {
                let cancel = self.maintenance_cancel.lock().unwrap().clone();
                self.unlocked()?;
                check_cancel(&cancel)?;
                let result = self.managed_sweep(method, p, &cancel);
                check_cancel(&cancel)?;
                result
            }
            _ => Err(Code("unknown_method").into()),
        }
    }

    fn server_stats(&self) -> Result<Value> {
        self.unlocked()?;
        let c = self.state.endpoint()?;
        let s = c.remote.requests().stats()?;
        let mut out = json!({"protocol":s.protocol,"server_version":s.server_version,"vault_initialized":s.vault_initialized,
            "blob_count":s.blob_count,"blob_bytes":s.blob_bytes,"log_head":s.log_head,"log_bytes":s.log_bytes,
            "disk_free_bytes":s.disk_free_bytes,"disk_total_bytes":s.disk_total_bytes,"disk_warning":s.disk_warning,
            "last_scrub_ms":s.last_scrub_ms,"scrub_corrupt_count":s.scrub_corrupt_count,
             "quota_bytes":s.quota_bytes,"used_bytes":s.used_bytes});
        if let Some(waiting) = s.waiting_polls {
            out["waiting_polls"] = json!(waiting);
        }
        if let Some(ops) = s.ops {
            out["ops"] = json!({"schema":ops.schema,"active_uploads":ops.active_uploads,"upload_limit":ops.upload_limit,
                "rate_rejections_total":ops.rate_rejections_total,"upload_rejections_total":ops.upload_rejections_total,
                "audit_dropped_total":ops.audit_dropped_total,"disk_state":ops.disk_state,
                "disk_available_bytes":ops.disk_available_bytes,"disk_warning_bytes":ops.disk_warning_bytes,
                "disk_sample_age_s":ops.disk_sample_age_s,"scrub_enabled":ops.scrub_enabled});
        }
        if let Ok(health) = c.remote.commits().health() {
            if let Some(live) = health.live {
                out["health_live"] = json!(live);
            }
        }
        if self.transport().is_interrupted() {
            return Err(SsyncError::Cancelled.into());
        }
        Ok(out)
    }
}
