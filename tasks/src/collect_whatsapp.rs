use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use workbench_core::config::resolve_path_template;
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::state::{atomic_write_bytes_unlocked, resolve_lock_path, FlockGuard};
use workbench_core::store::{max_rfc3339, CursorRow, NewEvent};
use workbench_core::CoreError;

use crate::{TaskContext, TaskId, TaskOutcome};

const SOURCE_KEY: &str = "collect_whatsapp";
const MAX_PAGES: usize = 50;
const MIN_BATCH_LIMIT: u32 = 1;
const MAX_BATCH_LIMIT: u32 = 2000;
const MAX_ENTITIES_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHAT_NAME_CHARS: usize = 120;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileStat {
    #[serde(default)]
    mtime_ns: u64,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WhatsappMeta {
    #[serde(default)]
    db_stat: FileStat,
    #[serde(default)]
    wal_stat: FileStat,
    #[serde(default)]
    whatsapp_running: bool,
    #[serde(default)]
    stale_alert_suppressed: bool,
}

#[derive(Debug, Deserialize)]
struct WhatsappReadOutput {
    ok: bool,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    unchanged: bool,
    #[serde(default)]
    whatsapp_running: bool,
    #[serde(default)]
    db_stat: FileStat,
    #[serde(default)]
    wal_stat: FileStat,
    #[serde(default)]
    max_pk: i64,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    #[allow(dead_code)]
    scanned_count: usize,
    #[serde(default)]
    messages: Vec<WhatsappMsg>,
}

#[derive(Debug, Deserialize)]
struct WhatsappMsg {
    pk: i64,
    jid: String,
    #[serde(default)]
    chat_name: String,
    #[serde(default, alias = "isFromMe")]
    is_from_me: bool,
    #[serde(default)]
    message_date_unix: i64,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    media_path: Option<String>,
    #[serde(default)]
    media_missing: bool,
}

async fn invoke_helper(helper_bin: &str, args: &[&str]) -> Result<WhatsappReadOutput, CoreError> {
    let out = run_command(ProcRequest {
        program: helper_bin,
        args,
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(30),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.output_truncated {
        return Err(CoreError::Proc(
            "workbench-helper whatsapp-read timed out or overflowed".into(),
        ));
    }

    let parsed: WhatsappReadOutput = serde_json::from_slice(&out.stdout).map_err(|e| {
        CoreError::Proc(format!(
            "invalid whatsapp-read JSON (exit={}): {e}",
            out.exit_code
        ))
    })?;

    if !parsed.ok {
        let code = parsed
            .error_code
            .unwrap_or_else(|| "whatsapp_read_failed".into());
        return Err(CoreError::Proc(format!("whatsapp-read error: {code}")));
    }
    if out.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "whatsapp-read exited with status {}",
            out.exit_code
        )));
    }

    Ok(parsed)
}

fn is_unsafe_chat_name_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn sanitize_chat_name(raw: &str) -> String {
    let collapsed = raw
        .chars()
        .filter(|c| !is_unsafe_chat_name_char(*c))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let redacted = redact(collapsed.trim()).text;
    redacted.chars().take(MAX_CHAT_NAME_CHARS).collect()
}

fn read_entities_json_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let sym_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat entities.json failed: {err}")),
    };
    if !sym_meta.file_type().is_file() {
        return Err("refusing to update non-regular/symlink entities.json".to_owned());
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        const MACOS_O_NOFOLLOW: i32 = 0x0100;
        const MACOS_O_NONBLOCK: i32 = 0x0004;
        opts.custom_flags(MACOS_O_NOFOLLOW | MACOS_O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|err| format!("open entities.json failed: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("fstat entities.json failed: {err}"))?;
    if !meta.file_type().is_file() {
        return Err("refusing to read non-regular entities.json".to_owned());
    }
    let mut raw = Vec::new();
    file.take(u64::try_from(MAX_ENTITIES_JSON_BYTES + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut raw)
        .map_err(|err| format!("read entities.json failed: {err}"))?;
    if raw.len() > MAX_ENTITIES_JSON_BYTES {
        return Err("refusing to read entities.json larger than 2 MiB".to_owned());
    }
    Ok(Some(raw))
}

fn merge_whatsapp_chat_names_into_entities(
    assistant_home: &Path,
    observed: &BTreeMap<String, String>,
) {
    if observed.is_empty() {
        return;
    }
    let lock_path = resolve_lock_path(assistant_home, "entities.lock");
    let _guard = match FlockGuard::acquire(&lock_path, false) {
        Ok(g) => g,
        Err(err) => {
            tracing::warn!(error = %err, "failed to acquire entities.lock for whatsapp chat_names");
            return;
        }
    };

    let entities_path = assistant_home.join("entities.json");
    let mut root = match read_entities_json_bounded(&entities_path) {
        Ok(None) => serde_json::Value::Object(serde_json::Map::new()),
        Ok(Some(raw)) => match serde_json::from_slice::<serde_json::Value>(&raw) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                tracing::warn!("refusing to overwrite non-object entities.json");
                return;
            }
            Err(err) => {
                tracing::warn!(error = %err, "refusing to overwrite corrupt entities.json");
                return;
            }
        },
        Err(msg) => {
            tracing::warn!("{msg}");
            return;
        }
    };

    let Some(root_obj) = root.as_object_mut() else {
        return;
    };
    let chat_names_val = root_obj
        .entry("chat_names")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if chat_names_val.is_null() {
        *chat_names_val = serde_json::Value::Object(serde_json::Map::new());
    }
    let Some(chat_names_map) = chat_names_val.as_object_mut() else {
        tracing::warn!("refusing to overwrite non-object chat_names in entities.json");
        return;
    };

    let mut dirty = false;
    for (jid, name) in observed {
        if chat_names_map.get(jid).and_then(|v| v.as_str()) != Some(name.as_str()) {
            chat_names_map.insert(jid.clone(), serde_json::Value::String(name.clone()));
            dirty = true;
        }
    }
    if !dirty {
        return;
    }

    match serde_json::to_vec_pretty(&root) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            if let Err(err) = atomic_write_bytes_unlocked(&entities_path, &bytes, 0o600) {
                tracing::warn!(error = %err, "failed to persist whatsapp chat_names into entities.json");
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to serialize entities.json after whatsapp chat_names merge");
        }
    }
}

fn is_whatsapp_group_jid(jid: &str) -> bool {
    let trimmed = jid.trim();
    const SUFFIX: &str = "@g.us";
    trimmed.len() > SUFFIX.len()
        && trimmed.len().checked_sub(SUFFIX.len()).is_some_and(|idx| {
            trimmed.is_char_boundary(idx) && trimmed[idx..].eq_ignore_ascii_case(SUFFIX)
        })
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let wcfg = &ctx.config.channels.whatsapp;
    if wcfg.db_path.trim().is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectWhatsapp,
            "whatsapp db_path not configured",
        ));
    }

    let whitelist: Vec<&str> = wcfg
        .whitelist_jids
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| is_whatsapp_group_jid(s))
        .collect();
    if whitelist.is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectWhatsapp,
            "whatsapp whitelist_jids empty or has no @g.us group JIDs (fail-closed)",
        ));
    }
    let jids_csv = whitelist.join(",");

    let resolved_db_path = resolve_path_template(&wcfg.db_path, &ctx.assistant_home);
    let db_path_str = resolved_db_path.to_string_lossy().into_owned();
    if db_path_str.trim().is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectWhatsapp,
            "whatsapp db_path not configured",
        ));
    }

    let effective_dry = ctx.dry_run
        || ctx.config.global.dry_run
        || ctx.config.tasks.get(SOURCE_KEY).is_some_and(|t| t.dry_run);

    let prev_cursor = {
        let store = ctx.store.lock().await;
        store.get_cursor(SOURCE_KEY)?
    };
    let prev_pk: i64 = prev_cursor
        .as_ref()
        .and_then(|c| c.last_ok_cursor.parse::<i64>().ok())
        .unwrap_or(0);
    let prev_meta: WhatsappMeta = prev_cursor
        .as_ref()
        .and_then(|c| serde_json::from_str(&c.meta_json).ok())
        .unwrap_or_default();
    let prev_fails = prev_cursor.as_ref().map_or(0, |c| c.consecutive_fails);

    let db_mtime_str = prev_meta.db_stat.mtime_ns.to_string();
    let db_size_str = prev_meta.db_stat.size.to_string();
    let wal_mtime_str = prev_meta.wal_stat.mtime_ns.to_string();
    let wal_size_str = prev_meta.wal_stat.size.to_string();

    let page_limit = wcfg.max_batch_rows.clamp(MIN_BATCH_LIMIT, MAX_BATCH_LIMIT);
    let limit_str = page_limit.to_string();
    let helper_bin = ctx.config.channels.integrations.swift_helper_bin.as_str();

    let fetched_at = Local::now().to_rfc3339();
    let mut latest_event_at = prev_cursor
        .as_ref()
        .map(|c| c.latest_event_at.clone())
        .unwrap_or_default();

    let mut cur_pk = prev_pk;
    let mut events = Vec::new();
    let mut fetched_count = 0usize;
    let mut pages_fetched = 0usize;
    let mut caught_up = false;
    let mut last_db_stat = FileStat::default();
    let mut last_wal_stat = FileStat::default();
    let mut last_whatsapp_running = prev_meta.whatsapp_running;
    let mut page_err: Option<CoreError> = None;
    let mut observed_chat_names: BTreeMap<String, String> = BTreeMap::new();

    for page in 0..MAX_PAGES {
        let after_pk_str = cur_pk.to_string();
        let mut args = vec![
            "whatsapp-read",
            "--db",
            db_path_str.as_str(),
            "--after-pk",
            &after_pk_str,
            "--limit",
            &limit_str,
            "--jids",
            &jids_csv,
        ];
        // Gate 1/3 stat guard applies only to Page 0; subsequent catch-up pages must omit stat flags.
        if page == 0 && prev_meta.db_stat.size > 0 {
            args.extend_from_slice(&[
                "--db-mtime-ns",
                &db_mtime_str,
                "--db-size",
                &db_size_str,
                "--wal-mtime-ns",
                &wal_mtime_str,
                "--wal-size",
                &wal_size_str,
            ]);
        }

        let parsed = match invoke_helper(helper_bin, &args).await {
            Ok(resp) => resp,
            Err(err) => {
                page_err = Some(err);
                break;
            }
        };

        if page == 0
            && parsed.unchanged
            && parsed.messages.is_empty()
            && parsed.max_pk <= cur_pk
            && !parsed.has_more
        {
            if let Some(prev) = prev_cursor.as_ref() {
                if prev.consecutive_fails > 0 || prev.writeback_status != "ok" {
                    let recovered = CursorRow {
                        source_key: SOURCE_KEY.into(),
                        latest_event_at: prev.latest_event_at.clone(),
                        source_updated_at: prev.source_updated_at.clone(),
                        last_ok_fetched_at: fetched_at,
                        last_ok_cursor: prev.last_ok_cursor.clone(),
                        processed_cursor: prev.processed_cursor.clone(),
                        writeback_status: "ok".into(),
                        last_err: String::new(),
                        consecutive_fails: 0,
                        meta_json: prev.meta_json.clone(),
                    };
                    let mut store = ctx.store.lock().await;
                    store.insert_events_with_cursor(&[], Some(&recovered))?;
                }
            }
            return Ok(if effective_dry {
                TaskOutcome::dry_run(TaskId::CollectWhatsapp, "whatsapp unchanged (0 writes)")
            } else {
                TaskOutcome::ok(TaskId::CollectWhatsapp, "whatsapp unchanged (0 writes)")
            });
        }

        let next_pk = parsed.max_pk.max(cur_pk);
        if parsed.has_more && next_pk <= cur_pk {
            page_err = Some(CoreError::Proc(
                "whatsapp-read pagination stalled: has_more=true without advancing max_pk".into(),
            ));
            break;
        }

        pages_fetched += 1;
        last_db_stat = parsed.db_stat;
        last_wal_stat = parsed.wal_stat;
        last_whatsapp_running = parsed.whatsapp_running;

        for m in &parsed.messages {
            // Defense-in-depth: strictly enforce group-only (@g.us) and whitelist membership (case-insensitive).
            let jid_trimmed = m.jid.trim();
            if !is_whatsapp_group_jid(jid_trimmed)
                || !whitelist
                    .iter()
                    .any(|w| w.eq_ignore_ascii_case(jid_trimmed))
            {
                continue;
            }
            let clean_chat_name = sanitize_chat_name(&m.chat_name);
            if !clean_chat_name.is_empty() {
                observed_chat_names.insert(m.jid.trim().to_owned(), clean_chat_name);
            }
            fetched_count += 1;
            let occurred_at = DateTime::<Utc>::from_timestamp(m.message_date_unix, 0)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| fetched_at.clone());
            latest_event_at = max_rfc3339(&latest_event_at, &occurred_at);
            let mut body = m.text.clone();
            if m.media_missing {
                if !body.is_empty() {
                    body.push(' ');
                }
                body.push_str("[media_missing]");
            } else if let Some(mp) = m.media_path.as_deref().filter(|s| !s.is_empty()) {
                if !body.is_empty() {
                    body.push(' ');
                }
                body.push_str(&format!("[media: {mp}]"));
            }
            events.push(NewEvent {
                channel: "whatsapp".into(),
                chat_id: m.jid.clone(),
                msg_id: m.pk.to_string(),
                sender: if m.is_from_me {
                    "me".into()
                } else {
                    m.sender.clone()
                },
                occurred_at,
                source_updated_at: fetched_at.clone(),
                fetched_at: fetched_at.clone(),
                provenance: if m.is_from_me {
                    "user_direct".into()
                } else {
                    "external_untrusted".into()
                },
                body,
                source_ref: format!("whatsapp:{}", m.jid),
                group_id: String::new(),
                is_self: m.is_from_me,
            });
        }

        cur_pk = next_pk;
        if !parsed.has_more {
            caught_up = true;
            break;
        }
    }

    if pages_fetched == 0 {
        let err = page_err.unwrap_or_else(|| {
            CoreError::Proc("whatsapp-read failed without returning a page".into())
        });
        let red_err = redact(&err.to_string()).text;
        let fail_cursor = CursorRow {
            source_key: SOURCE_KEY.into(),
            latest_event_at: prev_cursor
                .as_ref()
                .map(|c| c.latest_event_at.clone())
                .unwrap_or_default(),
            source_updated_at: prev_cursor
                .as_ref()
                .map(|c| c.source_updated_at.clone())
                .unwrap_or_default(),
            last_ok_fetched_at: prev_cursor
                .as_ref()
                .map(|c| c.last_ok_fetched_at.clone())
                .unwrap_or_default(),
            last_ok_cursor: prev_cursor
                .as_ref()
                .map(|c| c.last_ok_cursor.clone())
                .unwrap_or_else(|| prev_pk.to_string()),
            processed_cursor: prev_cursor
                .as_ref()
                .map(|c| c.processed_cursor.clone())
                .unwrap_or_else(|| prev_pk.to_string()),
            writeback_status: "fail".into(),
            last_err: red_err,
            consecutive_fails: prev_fails.saturating_add(1),
            meta_json: prev_cursor
                .as_ref()
                .map(|c| c.meta_json.clone())
                .unwrap_or_else(|| "{}".into()),
        };
        let mut store = ctx.store.lock().await;
        if let Err(db_err) = store.insert_events_with_cursor(&[], Some(&fail_cursor)) {
            tracing::warn!(error = %db_err, "failed to persist collect_whatsapp failure cursor");
        }
        return Err(err);
    }

    // Only persist new db_stat/wal_stat when caught all the way up (!has_more); otherwise clear
    // stat metadata so the next tick immediately resumes remaining pages without Gate 3 stall.
    let (persisted_db_stat, persisted_wal_stat) = if caught_up && page_err.is_none() {
        (last_db_stat, last_wal_stat)
    } else {
        (FileStat::default(), FileStat::default())
    };
    let next_meta = WhatsappMeta {
        db_stat: persisted_db_stat,
        wal_stat: persisted_wal_stat,
        whatsapp_running: last_whatsapp_running,
        stale_alert_suppressed: !last_whatsapp_running,
    };
    let next_pk_str = cur_pk.to_string();

    if let Some(err) = page_err {
        if !effective_dry && !observed_chat_names.is_empty() {
            merge_whatsapp_chat_names_into_entities(&ctx.assistant_home, &observed_chat_names);
        }
        let red_err = redact(&err.to_string()).text;
        let cursor = CursorRow {
            source_key: SOURCE_KEY.into(),
            latest_event_at: latest_event_at.clone(),
            source_updated_at: latest_event_at,
            last_ok_fetched_at: fetched_at,
            last_ok_cursor: next_pk_str.clone(),
            processed_cursor: next_pk_str,
            writeback_status: "partial".into(),
            last_err: red_err.clone(),
            consecutive_fails: prev_fails.saturating_add(1),
            meta_json: serde_json::to_string(&next_meta)?,
        };
        let mut store = ctx.store.lock().await;
        let batch = store.insert_events_with_cursor(&events, Some(&cursor))?;
        let mut wa_name_map = crate::load_entity_chat_name_map(&ctx.assistant_home);
        for (jid, name) in &observed_chat_names {
            if !name.trim().is_empty() {
                wa_name_map.insert(jid.clone(), name.trim().to_owned());
            }
        }
        let coverage_range = crate::format_coverage_range(
            &format!("白名单监控 {} 个群（部分成功）", whitelist.len()),
            &batch.inserted_by_chat,
            &wa_name_map,
            &[],
        );
        return Ok(TaskOutcome {
            task_id: TaskId::CollectWhatsapp,
            status: "partial".into(),
            fetched_count,
            inserted_count: batch.inserted,
            skipped_count: batch.skipped,
            redacted_count: batch.redacted_count,
            llm_calls: 0,
            est_tokens: 0,
            summary: format!(
                "max_pk={}, {} messages inserted across {} pages (partial: more pending)",
                cursor.last_ok_cursor, batch.inserted, pages_fetched
            ),
            coverage_range,
            error_summary: red_err,
        });
    }

    let cursor = CursorRow {
        source_key: SOURCE_KEY.into(),
        latest_event_at: latest_event_at.clone(),
        source_updated_at: latest_event_at,
        last_ok_fetched_at: fetched_at,
        last_ok_cursor: next_pk_str.clone(),
        processed_cursor: next_pk_str,
        writeback_status: "ok".into(),
        last_err: String::new(),
        consecutive_fails: 0,
        meta_json: serde_json::to_string(&next_meta)?,
    };

    let mut store = ctx.store.lock().await;
    let batch = store.insert_events_with_cursor(&events, Some(&cursor))?;

    if !effective_dry && !observed_chat_names.is_empty() {
        merge_whatsapp_chat_names_into_entities(&ctx.assistant_home, &observed_chat_names);
    }

    let summary = if caught_up {
        format!(
            "max_pk={}, {} messages inserted",
            cursor.last_ok_cursor, batch.inserted
        )
    } else {
        format!(
            "max_pk={}, {} messages inserted ({} pages, more pending)",
            cursor.last_ok_cursor, batch.inserted, pages_fetched
        )
    };

    let mut wa_name_map = crate::load_entity_chat_name_map(&ctx.assistant_home);
    for (jid, name) in &observed_chat_names {
        if !name.trim().is_empty() {
            wa_name_map.insert(jid.clone(), name.trim().to_owned());
        }
    }
    let coverage_range = crate::format_coverage_range(
        &format!("白名单监控 {} 个群", whitelist.len()),
        &batch.inserted_by_chat,
        &wa_name_map,
        &[],
    );

    Ok(TaskOutcome {
        task_id: TaskId::CollectWhatsapp,
        status: if effective_dry { "dry_run" } else { "ok" }.into(),
        fetched_count,
        inserted_count: batch.inserted,
        skipped_count: batch.skipped,
        redacted_count: batch.redacted_count,
        llm_calls: 0,
        est_tokens: 0,
        summary,
        coverage_range,
        error_summary: String::new(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn merge_whatsapp_chat_names_preserves_keys_creates_missing_and_skips_corrupt_or_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "wb-wa-entities-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::create_dir_all(&dir);
        let entities_path = dir.join("entities.json");

        let mut observed = BTreeMap::new();
        observed.insert(
            "120363000000000001@g.us".to_owned(),
            "Client Launch Group".to_owned(),
        );

        // 1. Missing entities.json -> creates minimal {"chat_names": {...}}
        merge_whatsapp_chat_names_into_entities(&dir, &observed);
        let created: serde_json::Value =
            serde_json::from_slice(&fs::read(&entities_path).unwrap()).unwrap();
        assert_eq!(
            created["chat_names"]["120363000000000001@g.us"],
            "Client Launch Group"
        );

        // 2. Existing entities.json with extra keys -> preserves all existing keys
        fs::write(
            &entities_path,
            r#"{"products":["MODEL_X"],"chat_names":{"50000000001@chatroom":"Supply Group"}}"#,
        )
        .unwrap();
        merge_whatsapp_chat_names_into_entities(&dir, &observed);
        let merged: serde_json::Value =
            serde_json::from_slice(&fs::read(&entities_path).unwrap()).unwrap();
        assert_eq!(merged["products"][0], "MODEL_X");
        assert_eq!(merged["chat_names"]["50000000001@chatroom"], "Supply Group");
        assert_eq!(
            merged["chat_names"]["120363000000000001@g.us"],
            "Client Launch Group"
        );

        // 3. Corrupt entities.json -> refuses to overwrite
        fs::write(&entities_path, "{broken json").unwrap();
        merge_whatsapp_chat_names_into_entities(&dir, &observed);
        assert_eq!(fs::read_to_string(&entities_path).unwrap(), "{broken json");

        // 4. Symlink entities.json -> refuses to follow/overwrite
        let outside = dir.join("outside.json");
        fs::write(&outside, r#"{"sentinel":true}"#).unwrap();
        fs::remove_file(&entities_path).unwrap();
        std::os::unix::fs::symlink(&outside, &entities_path).unwrap();
        merge_whatsapp_chat_names_into_entities(&dir, &observed);
        assert_eq!(
            fs::read_to_string(&outside).unwrap(),
            r#"{"sentinel":true}"#
        );

        // 5. Oversized entities.json (> 2 MiB) -> refuses to read/overwrite
        fs::remove_file(&entities_path).unwrap();
        let big = format!(
            r#"{{"pad":"{}"}}"#,
            "a".repeat(MAX_ENTITIES_JSON_BYTES + 16)
        );
        fs::write(&entities_path, &big).unwrap();
        merge_whatsapp_chat_names_into_entities(&dir, &observed);
        assert_eq!(
            fs::metadata(&entities_path).unwrap().len() as usize,
            big.len()
        );

        // 6. sanitize_chat_name strips bidi/zero-width chars, redacts phone, caps at 120 chars
        let dirty = format!(
            "\u{202E}Launch\u{200B} Team 13800138000 {}",
            "X".repeat(150)
        );
        let cleaned = sanitize_chat_name(&dirty);
        assert!(!cleaned.contains('\u{202E}'));
        assert!(!cleaned.contains('\u{200B}'));
        assert!(!cleaned.contains("13800138000"));
        assert!(cleaned.chars().count() <= MAX_CHAT_NAME_CHARS);

        let _ = fs::remove_dir_all(&dir);
    }
}
