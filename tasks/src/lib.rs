#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod collect_dev;
pub mod collect_feishu;
pub mod collect_wechat;
pub mod collect_whatsapp;
pub mod context;
pub mod job_digest_and_health;
pub mod persona_learner;
pub mod phoneme_corrector;
pub mod pipeline_invoice;
pub mod pipeline_voice;
pub mod voice_speaker;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::redact::redact;
use workbench_core::state::update_health_locked;
use workbench_core::store::{NewRun, Store, TaskScheduleRow};
use workbench_core::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskId {
    CollectWechat,
    CollectWhatsapp,
    CollectFeishu,
    CollectDev,
    PipelineInvoice,
    PipelineVoice,
    JobDigestAndHealth,
}

impl TaskId {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskId::CollectWechat => "collect_wechat",
            TaskId::CollectWhatsapp => "collect_whatsapp",
            TaskId::CollectFeishu => "collect_feishu",
            TaskId::CollectDev => "collect_dev",
            TaskId::PipelineInvoice => "pipeline_invoice",
            TaskId::PipelineVoice => "pipeline_voice",
            TaskId::JobDigestAndHealth => "job_digest_and_health",
        }
    }

    pub fn all() -> &'static [TaskId] {
        &[
            TaskId::CollectWechat,
            TaskId::CollectWhatsapp,
            TaskId::CollectFeishu,
            TaskId::CollectDev,
            TaskId::PipelineInvoice,
            TaskId::PipelineVoice,
            TaskId::JobDigestAndHealth,
        ]
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskId {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "collect_wechat" => Ok(TaskId::CollectWechat),
            "collect_whatsapp" => Ok(TaskId::CollectWhatsapp),
            "collect_feishu" => Ok(TaskId::CollectFeishu),
            "collect_dev" => Ok(TaskId::CollectDev),
            "pipeline_invoice" => Ok(TaskId::PipelineInvoice),
            "pipeline_voice" => Ok(TaskId::PipelineVoice),
            "job_digest_and_health" => Ok(TaskId::JobDigestAndHealth),
            other => Err(CoreError::InvalidInput(format!("unknown task_id: {other}"))),
        }
    }
}

pub struct TaskContext {
    pub assistant_home: PathBuf,
    pub config: Arc<Config>,
    pub store: Arc<Mutex<Store>>,
    pub llm: Option<Arc<LlmClient>>,
    pub notifier: Arc<NotifyDispatcher>,
    pub dry_run: bool,
    pub force_digest: bool,
    pub now: DateTime<Local>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskOutcome {
    pub task_id: TaskId,
    pub status: String,
    pub fetched_count: usize,
    pub inserted_count: usize,
    pub skipped_count: usize,
    pub redacted_count: usize,
    pub llm_calls: usize,
    pub est_tokens: usize,
    pub summary: String,
    #[serde(default)]
    pub coverage_range: String,
    pub error_summary: String,
}

impl TaskOutcome {
    pub fn ok(task_id: TaskId, summary: impl Into<String>) -> Self {
        Self {
            task_id,
            status: "ok".into(),
            fetched_count: 0,
            inserted_count: 0,
            skipped_count: 0,
            redacted_count: 0,
            llm_calls: 0,
            est_tokens: 0,
            summary: summary.into(),
            coverage_range: String::new(),
            error_summary: String::new(),
        }
    }

    pub fn dry_run(task_id: TaskId, summary: impl Into<String>) -> Self {
        Self {
            status: "dry_run".into(),
            ..Self::ok(task_id, summary)
        }
    }

    pub fn skipped(task_id: TaskId, summary: impl Into<String>) -> Self {
        Self {
            status: "skipped".into(),
            ..Self::ok(task_id, summary)
        }
    }

    pub fn fail(task_id: TaskId, error_summary: impl Into<String>) -> Self {
        Self {
            status: "fail".into(),
            error_summary: redact(&error_summary.into()).text,
            ..Self::ok(task_id, "")
        }
    }
}

pub async fn dispatch_task(task_id: TaskId, ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let started_at = Local::now().to_rfc3339();
    let timer = Instant::now();

    let res = match task_id {
        TaskId::CollectWechat => Box::pin(collect_wechat::run(ctx)).await,
        TaskId::CollectWhatsapp => Box::pin(collect_whatsapp::run(ctx)).await,
        TaskId::CollectFeishu => Box::pin(collect_feishu::run(ctx)).await,
        TaskId::CollectDev => Box::pin(collect_dev::run(ctx)).await,
        TaskId::PipelineInvoice => Box::pin(pipeline_invoice::run(ctx)).await,
        TaskId::PipelineVoice => Box::pin(pipeline_voice::run(ctx)).await,
        TaskId::JobDigestAndHealth => Box::pin(job_digest_and_health::run(ctx)).await,
    };

    let duration_ms = i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
    let finished_at = Local::now().to_rfc3339();

    let outcome = match res {
        Ok(o) => o,
        Err(err) => {
            let err_msg = redact(&err.to_string()).text;
            let mut store = ctx.store.lock().await;
            let _ = store.record_run(&NewRun {
                task_id: task_id.as_str().into(),
                started_at,
                finished_at: finished_at.clone(),
                duration_ms,
                exit_code: 1,
                status: "fail".into(),
                coverage_range: String::new(),
                fetched_count: 0,
                inserted_count: 0,
                skipped_count: 0,
                redacted_count: 0,
                llm_calls: 0,
                est_tokens: 0,
                error_summary: err_msg.clone(),
            });
            let prev_slot_key = store
                .get_task_schedule(task_id.as_str())
                .ok()
                .flatten()
                .map(|r| r.last_slot_key)
                .unwrap_or_default();
            let _ = store.upsert_task_schedule(&TaskScheduleRow {
                task_id: task_id.as_str().into(),
                last_run_at: finished_at.clone(),
                last_status: "fail".into(),
                last_slot_key: prev_slot_key,
                updated_at: finished_at,
            });
            drop(store);
            let _ = update_source_health(ctx, task_id, "fail", "", &err_msg);
            return Err(err);
        }
    };

    {
        let mut store = ctx.store.lock().await;
        store.record_run(&NewRun {
            task_id: task_id.as_str().into(),
            started_at,
            finished_at: finished_at.clone(),
            duration_ms,
            exit_code: 0,
            status: outcome.status.clone(),
            coverage_range: if outcome.coverage_range.trim().is_empty() {
                redact(&outcome.summary).text
            } else {
                redact(&outcome.coverage_range).text
            },
            fetched_count: outcome.fetched_count,
            inserted_count: outcome.inserted_count,
            skipped_count: outcome.skipped_count,
            redacted_count: outcome.redacted_count,
            llm_calls: outcome.llm_calls,
            est_tokens: outcome.est_tokens,
            error_summary: outcome.error_summary.clone(),
        })?;
        let prev_slot_key = store
            .get_task_schedule(task_id.as_str())?
            .map(|r| r.last_slot_key)
            .unwrap_or_default();
        store.upsert_task_schedule(&TaskScheduleRow {
            task_id: task_id.as_str().into(),
            last_run_at: finished_at.clone(),
            last_status: outcome.status.clone(),
            last_slot_key: prev_slot_key,
            updated_at: finished_at,
        })?;
    }

    let _ = update_source_health(
        ctx,
        task_id,
        &outcome.status,
        &outcome.summary,
        &outcome.error_summary,
    );

    Ok(outcome)
}

pub(crate) fn load_entity_chat_name_map(assistant_home: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(val) = persona_learner::load_entities_json(assistant_home) else {
        return map;
    };
    if let Some(obj) = val.get("chat_names").and_then(serde_json::Value::as_object) {
        for (k, v) in obj {
            if let Some(name) = v.as_str() {
                let clean = name.trim();
                let key = k.trim();
                if !key.is_empty() && !clean.is_empty() {
                    map.insert(key.to_owned(), clean.to_owned());
                }
            }
        }
    }
    map
}

fn friendly_chat_label(
    channel: &str,
    chat_id: &str,
    chat_names: &BTreeMap<String, String>,
) -> String {
    match (channel, chat_id) {
        ("feishu_mail", "inbox") => return "飞书邮件(收件箱)".into(),
        ("feishu_mail", "sent") => return "飞书邮件(已发)".into(),
        ("feishu_calendar", "calendar_agenda") => return "飞书日程".into(),
        ("feishu_calendar", "calendar_conflicts") => return "日程冲突".into(),
        ("feishu_task", "my_tasks") => return "飞书任务".into(),
        _ => {}
    }
    if let Some(name) = chat_names
        .get(chat_id)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    chat_id.to_owned()
}

/// Builds a two-line human-readable coverage summary for `runs.coverage_range`:
/// line 1 is compact (suitable for list rows), line 2 lists scanned group names (shown in details).
pub(crate) fn format_coverage_range(
    scope_label: &str,
    inserted_by_chat: &BTreeMap<(String, String), usize>,
    chat_names: &BTreeMap<String, String>,
    scanned_names: &[String],
) -> String {
    let mut new_entries: Vec<(String, usize)> = inserted_by_chat
        .iter()
        .map(|((ch, cid), cnt)| (friendly_chat_label(ch, cid, chat_names), *cnt))
        .collect();
    new_entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let line1 = if new_entries.is_empty() {
        format!("{scope_label}（无新增）")
    } else {
        const MAX_NEW_INLINE: usize = 8;
        let shown: Vec<String> = new_entries
            .iter()
            .take(MAX_NEW_INLINE)
            .map(|(name, cnt)| format!("{name}({cnt})"))
            .collect();
        let extra = new_entries.len().saturating_sub(MAX_NEW_INLINE);
        if extra > 0 {
            format!(
                "{scope_label}；新增：{} 等 {} 处",
                shown.join("、"),
                new_entries.len()
            )
        } else {
            format!("{scope_label}；新增：{}", shown.join("、"))
        }
    };

    if scanned_names.is_empty() {
        return line1;
    }

    let mut unique_scanned: Vec<&str> = Vec::new();
    for s in scanned_names {
        let t = s.trim();
        if !t.is_empty() && !unique_scanned.contains(&t) {
            unique_scanned.push(t);
        }
    }
    if unique_scanned.is_empty() {
        return line1;
    }
    const MAX_SCANNED_INLINE: usize = 20;
    let shown_scanned: Vec<&str> = unique_scanned
        .iter()
        .take(MAX_SCANNED_INLINE)
        .copied()
        .collect();
    let extra_scanned = unique_scanned.len().saturating_sub(MAX_SCANNED_INLINE);
    let line2 = if extra_scanned > 0 {
        format!(
            "巡检范围：{} 等 {} 个群",
            shown_scanned.join("、"),
            unique_scanned.len()
        )
    } else {
        format!("巡检范围：{}", shown_scanned.join("、"))
    };
    format!("{line1}\n{line2}")
}

fn update_source_health(
    ctx: &TaskContext,
    task_id: TaskId,
    status: &str,
    sample: &str,
    err_msg: &str,
) -> Result<(), CoreError> {
    let now_str = Local::now().to_rfc3339();
    let red_err = redact(err_msg).text;
    let red_sample = redact(sample).text;
    let paused = ctx.config.global.paused;
    let is_dry_run_ctx = ctx.dry_run
        || ctx.config.global.dry_run
        || ctx
            .config
            .tasks
            .get(task_id.as_str())
            .is_some_and(|t| t.dry_run);
    let effective_status = if status == "ok" && is_dry_run_ctx {
        "dry_run"
    } else {
        status
    };
    let _ = update_health_locked(&ctx.assistant_home, |health| {
        health.updated_at = now_str.clone();
        health.global_paused = paused;

        let entry = health
            .sources
            .entry(task_id.as_str().to_owned())
            .or_default();
        match effective_status {
            "fail" | "partial" => {
                entry.status = effective_status.to_owned();
                entry.consecutive_fails = entry.consecutive_fails.saturating_add(1);
                entry.last_err = red_err;
                if effective_status == "partial" && !red_sample.is_empty() {
                    entry.last_sample = red_sample;
                }
            }
            "skipped" | "dry_run" => {
                if entry.consecutive_fails == 0 {
                    entry.status = effective_status.to_owned();
                }
                if !red_sample.is_empty() {
                    entry.last_sample = red_sample;
                }
            }
            _ => {
                entry.status = effective_status.to_owned();
                entry.consecutive_fails = 0;
                entry.last_err.clear();
                entry.last_ok_fetched_at = now_str;
                entry.last_sample = red_sample;
            }
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_coverage_range_formats_new_groups_special_ids_and_scanned_list() {
        let mut names = BTreeMap::new();
        names.insert("oc_alpha".to_owned(), "Alpha Team".to_owned());
        names.insert("oc_beta".to_owned(), "Beta Team".to_owned());

        let mut inserted = BTreeMap::new();
        inserted.insert(("feishu".to_owned(), "oc_alpha".to_owned()), 2);
        inserted.insert(("feishu_mail".to_owned(), "inbox".to_owned()), 3);

        let scanned = vec![
            "Alpha Team".to_owned(),
            "Beta Team".to_owned(),
            "Alpha Team".to_owned(),
        ];
        let out = format_coverage_range("已巡检 2/4 群", &inserted, &names, &scanned);
        assert_eq!(
            out,
            "已巡检 2/4 群；新增：飞书邮件(收件箱)(3)、Alpha Team(2)\n巡检范围：Alpha Team、Beta Team"
        );

        let empty_out = format_coverage_range("已巡检 2 群", &BTreeMap::new(), &names, &[]);
        assert_eq!(empty_out, "已巡检 2 群（无新增）");
    }

    #[test]
    fn format_coverage_range_caps_large_group_lists() {
        let mut inserted = BTreeMap::new();
        let mut scanned = Vec::new();
        for i in 0..25 {
            inserted.insert(("feishu".to_owned(), format!("oc_{i:02}")), 1);
            scanned.push(format!("Group-{i:02}"));
        }
        let out = format_coverage_range("已巡检 25/25 群", &inserted, &BTreeMap::new(), &scanned);
        assert!(out.contains("等 25 处"));
        assert!(out.contains("等 25 个群"));
    }
}
