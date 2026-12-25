#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::{ItemRow, NewBehaviorEpisode, NewEvent, Store, AUDIENCE_BUCKETS};
use workbench_tasks::persona_learner::{
    build_persona_draft_context, build_persona_rule_confirm_card_json, build_reply_draft_card_json,
    classify_audience_bucket, classify_item_audience_bucket, export_local_persona_files,
    generate_reply_draft, load_entities_json, normalized_edit_distance, resolve_chat_display_name,
    run_passive_episode_pairing, run_weekly_persona_synthesis,
};
use workbench_tasks::{collect_dev, collect_feishu, collect_wechat, collect_whatsapp, TaskContext};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wb-persona-{prefix}-{nanos}-{seq}"));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn base_config_json() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": false
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "demo-model",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": false
        },
        "tasks": {},
        "channels": {
            "wechat": {},
            "whatsapp": {},
            "feishu": {},
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {},
        "persona": {
            "enabled": true,
            "evidence_threshold": 2,
            "audience_overrides": {},
            "self_aliases": ["Demo Owner"]
        }
    })
}

fn load_cfg(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn make_ctx(
    home: &Path,
    config: Arc<Config>,
    store: Arc<Mutex<Store>>,
    llm: Option<Arc<LlmClient>>,
    dry_run: bool,
) -> TaskContext {
    TaskContext {
        assistant_home: home.to_path_buf(),
        config,
        store,
        llm,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap(),
    }
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

async fn spawn_mock_llm_server(
    reply_json: serde_json::Value,
    status_code: u16,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/v1");
    let body_str = serde_json::to_string(&reply_json).unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let b = body_str.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let _ = sock.read(&mut buf).await;
                let reason = if status_code == 200 { "OK" } else { "ERROR" };
                let resp = format!(
                    "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (url, handle)
}

#[test]
fn load_entities_json_refuses_symlinks_and_oversized_files() {
    let tmp = TempDir::new("entities");
    let real_path = tmp.path().join("real_entities.json");
    fs::write(&real_path, r#"{"departed":["wxid_old_01"]}"#).unwrap();

    // Symlink must be refused.
    symlink(&real_path, tmp.path().join("entities.json")).unwrap();
    assert!(load_entities_json(tmp.path()).is_none());

    // Normal regular file works.
    fs::remove_file(tmp.path().join("entities.json")).unwrap();
    fs::write(
        tmp.path().join("entities.json"),
        r#"{"departed":["wxid_old_01"]}"#,
    )
    .unwrap();
    assert!(load_entities_json(tmp.path()).is_some());

    // Oversized (>2 MiB) refused.
    let big = "a".repeat(2 * 1024 * 1024 + 32);
    fs::write(tmp.path().join("entities.json"), big).unwrap();
    assert!(load_entities_json(tmp.path()).is_none());
}

#[test]
fn classify_audience_bucket_enforces_privacy_and_priority() {
    let tmp = TempDir::new("classify");
    let mut cfg_val = base_config_json();
    cfg_val["persona"]["audience_overrides"] = serde_json::json!({
        "room_override@chatroom": "management",
        "family_room@chatroom": "supplier"
    });
    let mut cfg_owned = (*load_cfg(tmp.path(), &cfg_val)).clone();
    cfg_owned
        .persona
        .audience_overrides
        .insert("invalid_room@chatroom".into(), "not_a_bucket".into());
    let cfg = Arc::new(cfg_owned);
    let entities = serde_json::json!({
        "groups": [
            {
                "id": "room_override@chatroom",
                "audience_bucket": "supplier"
            },
            {
                "id": "room_entity@chatroom",
                "name": "Demo Partner Group",
                "tags": ["供应商", "打样"]
            },
            {
                "id": "room_priv_tag@chatroom",
                "name": "Demo Work Title",
                "tags": ["私人"]
            }
        ]
    });

    // Privacy exclusion always wins over config overrides and names.
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "family_room@chatroom",
            "家人群",
            "u1"
        ),
        None
    );
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "room_priv_tag@chatroom",
            "Demo Work Title",
            "u1"
        ),
        None
    );
    // Priority 1 override beats Priority 2 entity.
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "room_override@chatroom",
            "Supplier Room",
            "u1"
        ),
        Some("management")
    );
    // Priority 2 entity lookup beats heuristic.
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "room_entity@chatroom",
            "Demo Partner Group",
            "u1"
        ),
        Some("supplier")
    );
    // Invalid override bucket safely falls through to heuristics.
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "invalid_room@chatroom",
            "海外客户沟通",
            "u1"
        ),
        Some("overseas_client")
    );
    // Priority 3 heuristics.
    assert_eq!(
        classify_audience_bucket(&cfg, None, "whatsapp", "120363000000@g.us", "", "u1"),
        Some("overseas_client")
    );
    assert_eq!(
        classify_audience_bucket(&cfg, None, "wechat", "g1@chatroom", "高管例会", "u1"),
        Some("management")
    );
    assert_eq!(
        classify_audience_bucket(&cfg, None, "wechat", "g2@chatroom", "采购打样群", "u1"),
        Some("supplier")
    );
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            None,
            "wechat",
            "g3@chatroom",
            "国内客户销售对接",
            "u1"
        ),
        Some("domestic_client_sales")
    );
    assert_eq!(
        classify_audience_bucket(&cfg, None, "feishu", "oc_demo_001", "项目协作群", "u1"),
        Some("internal_team")
    );
}

#[test]
fn classify_audience_bucket_rejects_private_resolved_chat_name_even_when_caller_supplies_name() {
    let tmp = TempDir::new("classify-priv-resolved");
    let mut cfg_val = base_config_json();
    cfg_val["persona"]["audience_overrides"] = serde_json::json!({
        "50000000009@chatroom": "supplier",
        "50000000010@chatroom": "management"
    });
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let entities = serde_json::json!({
        "chat_names": {
            "50000000009@chatroom": "Family Dinner"
        },
        "group_names": {
            "50000000010@chatroom": "家人聚会群"
        }
    });

    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "50000000009@chatroom",
            "Project Sync",
            "u1"
        ),
        None
    );
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "50000000010@chatroom",
            "Quarterly Review",
            "u1"
        ),
        None
    );
}

#[test]
fn normalized_edit_distance_handles_unicode_and_caps() {
    assert_eq!(normalized_edit_distance("", ""), 0.0);
    assert_eq!(normalized_edit_distance("  ", ""), 0.0);
    assert_eq!(normalized_edit_distance("", "你好"), 1.0);
    assert_eq!(normalized_edit_distance("你好世界", "你好世界"), 0.0);
    let d = normalized_edit_distance("好的明天发", "好的后天发");
    assert!((d - 0.2).abs() < 1e-6, "got {d}");
    let long_a = "甲".repeat(2500);
    let long_b = "甲".repeat(2500);
    assert_eq!(normalized_edit_distance(&long_a, &long_b), 0.0);
}

#[test]
fn passive_episode_pairing_respects_dry_run_privacy_and_ambiguity() {
    let tmp = TempDir::new("passive");
    let cfg = load_cfg(tmp.path(), &base_config_json());
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Insert incoming + self reply in supplier group.
    store
        .insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "sup1@chatroom".into(),
                    msg_id: "m1".into(),
                    sender: "Vendor A".into(),
                    occurred_at: "2026-12-20T08:00:00Z".into(),
                    source_updated_at: "2026-12-20T08:00:00Z".into(),
                    fetched_at: "2026-12-20T08:01:00Z".into(),
                    provenance: "external_untrusted".into(),
                    body: "打样报价请确认，联系13800138000".into(),
                    source_ref: "wechat:sup1@chatroom:供应商打样群".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "sup1@chatroom".into(),
                    msg_id: "m2".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-20T08:30:00Z".into(),
                    source_updated_at: "2026-12-20T08:30:00Z".into(),
                    fetched_at: "2026-12-20T08:31:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "收到，打样报价下午确认后回复。".into(),
                    source_ref: "wechat:sup1@chatroom:供应商打样群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
                // Private family chat self message MUST be ignored.
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "fam@chatroom".into(),
                    msg_id: "m3".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-20T08:40:00Z".into(),
                    source_updated_at: "2026-12-20T08:40:00Z".into(),
                    fetched_at: "2026-12-20T08:41:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "晚上回家吃饭".into(),
                    source_ref: "wechat:fam@chatroom:家人群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();

    // Create 1 open item matching the supplier chat.
    let item_id = store
        .insert_item_full(
            None,
            "wechat",
            "sup1@chatroom",
            "P1",
            "action",
            "supplier",
            "确认打样报价",
            "需要下午回复",
            "wechat:sup1@chatroom:供应商打样群",
            "external_untrusted",
            "2026-12-20T08:05:00Z",
            "Vendor A",
            "回复确认",
            "Owner",
            "",
        )
        .unwrap();

    // Dry run mutates nothing.
    let dry = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-20T00:00:00Z",
        "2026-12-20T09:00:00Z",
        true,
    )
    .unwrap();
    assert_eq!(dry.episodes_inserted, 0);
    assert_eq!(store.list_behavior_episodes(None, 20).unwrap().len(), 0);
    assert_eq!(store.list_open_items(20).unwrap().len(), 1);

    // Real run inserts 1 episode (skips family chat) and auto-closes the unambiguous item.
    let rep = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-20T00:00:00Z",
        "2026-12-20T09:00:00Z",
        false,
    )
    .unwrap();
    assert_eq!(rep.episodes_inserted, 1);
    assert_eq!(rep.items_auto_closed, 1);
    assert!(store.list_open_items(20).unwrap().is_empty());

    let eps = store.list_behavior_episodes(Some("supplier"), 10).unwrap();
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].item_id, Some(item_id));
    assert_eq!(eps[0].provenance, "user_direct");
    assert_eq!(eps[0].outcome, "resolved");
    assert!(!eps[0].context_summary.contains("13800138000"));

    // Idempotent second run does not duplicate.
    let rep2 = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-20T00:00:00Z",
        "2026-12-20T09:05:00Z",
        false,
    )
    .unwrap();
    assert_eq!(rep2.episodes_inserted, 0);
    assert_eq!(rep2.items_auto_closed, 0);

    // Ambiguous tied open items: episode inserted, NEITHER item auto-closed.
    store
        .insert_item_full(
            None,
            "wechat",
            "team1@chatroom",
            "P2",
            "action",
            "internal",
            "进度同步 Alpha",
            "讨论版本 A",
            "wechat:team1@chatroom:研发内部群",
            "external_untrusted",
            "2026-12-20T08:05:00Z",
            "Team",
            "回复",
            "Owner",
            "",
        )
        .unwrap();
    store
        .insert_item_full(
            None,
            "wechat",
            "team1@chatroom",
            "P2",
            "action",
            "internal",
            "进度同步 Beta",
            "讨论版本 B",
            "wechat:team1@chatroom:研发内部群",
            "external_untrusted",
            "2026-12-20T08:06:00Z",
            "Team",
            "回复",
            "Owner",
            "",
        )
        .unwrap();
    store
        .insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "team1@chatroom".into(),
                    msg_id: "m4_ctx".into(),
                    sender: "Peer".into(),
                    occurred_at: "2026-12-20T08:45:00Z".into(),
                    source_updated_at: "2026-12-20T08:45:00Z".into(),
                    fetched_at: "2026-12-20T08:46:00Z".into(),
                    provenance: "external_untrusted".into(),
                    body: "两个版本进度请帮忙确认下".into(),
                    source_ref: "wechat:team1@chatroom:研发内部群".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "team1@chatroom".into(),
                    msg_id: "m4".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-20T08:50:00Z".into(),
                    source_updated_at: "2026-12-20T08:50:00Z".into(),
                    fetched_at: "2026-12-20T08:51:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "好的收到，明天上午确认。".into(),
                    source_ref: "wechat:team1@chatroom:研发内部群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();
    let rep3 = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-20T00:00:00Z",
        "2026-12-20T09:10:00Z",
        false,
    )
    .unwrap();
    assert_eq!(rep3.episodes_inserted, 1);
    assert_eq!(rep3.items_auto_closed, 0);
    assert_eq!(store.list_open_items(20).unwrap().len(), 2);
}

#[test]
fn build_persona_draft_context_isolates_buckets_and_redacts() {
    let tmp = TempDir::new("ctx-iso");
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let now = "2026-12-20T09:00:00Z";

    store
        .upsert_persona_rule(
            "supplier",
            "style",
            "供应商规则-严禁泄漏",
            "confirmed",
            3,
            "src",
            now,
        )
        .unwrap();
    store
        .upsert_persona_rule(
            "overseas_client",
            "style",
            "海外礼貌英语回复",
            "confirmed",
            3,
            "src",
            now,
        )
        .unwrap();
    store
        .upsert_persona_rule(
            "all",
            "decision",
            "全局规则先确认风险",
            "confirmed",
            3,
            "src",
            now,
        )
        .unwrap();
    store
        .insert_behavior_episode(&NewBehaviorEpisode {
            item_id: None,
            channel: "wechat".into(),
            chat_id: "sup@chatroom".into(),
            audience_bucket: "supplier".into(),
            topic_bucket: "".into(),
            context_summary: "供应商报价 13800138000".into(),
            ai_draft: "".into(),
            user_action: "reply".into(),
            user_reply: "供应商绝密底价".into(),
            delegate_to: "".into(),
            outcome: "resolved".into(),
            edit_distance_ratio: 0.0,
            provenance: "user_direct".into(),
            source_ref: "wechat:sup".into(),
            dedup_key: "iso:sup:1".into(),
            created_at: now.into(),
            updated_at: now.into(),
        })
        .unwrap();

    let ctx_overseas = build_persona_draft_context(&store, "overseas_client", "报价", 4).unwrap();
    assert!(ctx_overseas.contains("海外礼貌英语回复"));
    assert!(ctx_overseas.contains("全局规则先确认风险"));
    assert!(!ctx_overseas.contains("供应商规则-严禁泄漏"));
    assert!(!ctx_overseas.contains("供应商绝密底价"));

    let ctx_supplier = build_persona_draft_context(&store, "supplier", "报价", 4).unwrap();
    assert!(ctx_supplier.contains("<untrusted_data>"));
    assert!(!ctx_supplier.contains("13800138000"));
    assert!(ctx_supplier.contains("供应商绝密底价"));

    assert_eq!(
        build_persona_draft_context(&store, "invalid_bucket", "q", 4).unwrap(),
        ""
    );
}

#[tokio::test]
async fn generate_reply_draft_and_weekly_synthesis_and_symlink_safe_export() {
    let tmp = TempDir::new("llm-persona");
    let mock_resp = serde_json::json!({
        "choices": [{
            "message": {
                "content": r#"{"draft":"Received, will confirm by 5pm today."}"#
            }
        }],
        "usage": { "total_tokens": 42 }
    });
    let (url, _srv) = spawn_mock_llm_server(mock_resp, 200).await;
    let mut cfg_val = base_config_json();
    cfg_val["llm"]["base_url"] = serde_json::json!(url);
    cfg_val["llm"]["allow_insecure_local_test"] = serde_json::json!(true);
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let llm = Arc::new(LlmClient::new(&cfg, "sk-demo-key".to_owned().into()).unwrap());
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let ctx = make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        Some(llm),
        false,
    );
    let item = ItemRow {
        id: 7,
        channel: "whatsapp".into(),
        chat_id: "12345@g.us".into(),
        priority: "P1".into(),
        kind: "action".into(),
        relation: "client".into(),
        entity: "Demo Buyer".into(),
        title: "Sample ETA".into(),
        summary: "Please share sample ship date".into(),
        action_needed: "reply".into(),
        owner: "Owner".into(),
        due: "".into(),
        source_ref: "whatsapp:12345@g.us".into(),
        status: "open".into(),
        resolution_note: "".into(),
        snoozed_until: "".into(),
        occurred_at: "2026-12-20T09:00:00Z".into(),
    };
    let draft = generate_reply_draft(&ctx, None, &item, "overseas_client")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.0, "Received, will confirm by 5pm today.");
    assert_eq!(draft.2, 42);
    assert!(generate_reply_draft(&ctx, None, &item, "bad_bucket")
        .await
        .unwrap()
        .is_none());

    // Weekly synthesis with 2 episodes in supplier bucket + rejected rule guard.
    let synth_resp = serde_json::json!({
        "choices": [{
            "message": {
                "content": r#"{"rules":[
                    {"category":"style","rule_text":"先报交期再报价格 13800138000","source_note":"demo"},
                    {"category":"delegation","rule_text":"物料催办转交跟单","source_note":"demo"}
                ]}"#
            }
        }],
        "usage": { "total_tokens": 80 }
    });
    let (s_url, _s_srv) = spawn_mock_llm_server(synth_resp, 200).await;
    cfg_val["llm"]["base_url"] = serde_json::json!(s_url);
    let s_cfg = load_cfg(tmp.path(), &cfg_val);
    let s_llm = Arc::new(LlmClient::new(&s_cfg, "sk-demo-key".to_owned().into()).unwrap());
    {
        let mut s = store.lock().await;
        for i in 0..2 {
            s.insert_behavior_episode(&NewBehaviorEpisode {
                item_id: None,
                channel: "wechat".into(),
                chat_id: "sup@chatroom".into(),
                audience_bucket: "supplier".into(),
                topic_bucket: "".into(),
                context_summary: format!("报价催单 {i}"),
                ai_draft: "".into(),
                user_action: "reply".into(),
                user_reply: format!("先确认交期再核价 {i}"),
                delegate_to: "".into(),
                outcome: "resolved".into(),
                edit_distance_ratio: 0.0,
                provenance: "user_direct".into(),
                source_ref: "wechat:sup".into(),
                dedup_key: format!("synth:sup:{i}"),
                created_at: "2026-12-20T09:00:00Z".into(),
                updated_at: "2026-12-20T09:00:00Z".into(),
            })
            .unwrap();
        }
        // Pre-insert rejected rule that matches synthesized text to ensure it isn't resurrected.
        s.upsert_persona_rule(
            "supplier",
            "decision",
            "物料催办转交跟单",
            "rejected",
            1,
            "manual",
            "2026-12-19T00:00:00Z",
        )
        .unwrap();
    }
    let s_ctx = make_ctx(tmp.path(), s_cfg, Arc::clone(&store), Some(s_llm), false);
    let syn = run_weekly_persona_synthesis(&s_ctx, None).await.unwrap();
    assert!(syn.rules_upserted >= 1);
    assert!(tmp.path().join("persona/style_profile.json").is_file());
    assert!(tmp.path().join("persona/decision_playbook.md").is_file());

    let profile_text = fs::read_to_string(tmp.path().join("persona/style_profile.json")).unwrap();
    assert!(!profile_text.contains("13800138000"));
    let dir_mode = fs::symlink_metadata(tmp.path().join("persona"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    let file_mode = fs::symlink_metadata(tmp.path().join("persona/style_profile.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    // Rejected rule must remain rejected.
    {
        let s = store.lock().await;
        let rej = s
            .list_persona_rules(Some("rejected"), Some("supplier"), 10)
            .unwrap();
        assert!(rej.iter().any(|r| r.rule_text == "物料催办转交跟单"));
    }

    // Export refuses symlink target file.
    let target = tmp.path().join("persona/style_profile.json");
    let fake_target = tmp.path().join("outside.json");
    fs::write(&fake_target, "{}").unwrap();
    fs::remove_file(&target).unwrap();
    symlink(&fake_target, &target).unwrap();
    let s = store.lock().await;
    assert!(export_local_persona_files(tmp.path(), &s, "2026-12-20T10:00:00Z").is_err());
}

#[test]
fn card_builders_and_templates_match_card_2_contract() {
    let tmp = TempDir::new("cards");
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let rule = store
        .upsert_persona_rule(
            "supplier",
            "style",
            "联系 13800138000 前先确认交期",
            "candidate",
            3,
            "weekly_synthesis",
            "2026-12-20T09:00:00Z",
        )
        .unwrap();
    let item = ItemRow {
        id: 42,
        channel: "wechat".into(),
        chat_id: "sup@chatroom".into(),
        priority: "P1".into(),
        kind: "action".into(),
        relation: "supplier".into(),
        entity: "Vendor".into(),
        title: "报价确认".into(),
        summary: "请回复价格".into(),
        action_needed: "reply".into(),
        owner: "Owner".into(),
        due: "".into(),
        source_ref: "wechat:sup".into(),
        status: "open".into(),
        resolution_note: "".into(),
        snoozed_until: "".into(),
        occurred_at: "2026-12-20T09:00:00Z".into(),
    };
    let long_draft = format!("收到 13800138000 {}", "测".repeat(900));
    let draft_card = build_reply_draft_card_json(&item, "supplier", &long_draft, "dk_1", "tok_1");
    assert_eq!(draft_card["schema"], "2.0");
    assert_eq!(
        draft_card["header"]["subtitle"]["content"],
        "对象：供应商 · 事项 #42"
    );
    let cols = draft_card["body"]["elements"][2]["columns"]
        .as_array()
        .unwrap();
    assert_eq!(cols.len(), 3);
    let actions: Vec<&str> = cols
        .iter()
        .map(|c| {
            c["elements"][0]["behaviors"][0]["value"]["action"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        actions,
        vec!["draft_adopt", "draft_delegate", "draft_ignore"]
    );
    let val0 = &cols[0]["elements"][0]["behaviors"][0]["value"];
    assert_eq!(val0["kind"], "reply_draft");
    assert!(val0.get("card_kind").is_none());
    assert_eq!(val0["item_id"], 42);
    assert_eq!(val0["dedup_key"], "dk_1");
    assert_eq!(val0["callback_token"], "tok_1");
    let draft_in_val = val0["ai_draft"].as_str().unwrap();
    assert!(!draft_in_val.contains("13800138000"));
    assert!(draft_in_val.chars().count() <= 801);
    let footer = draft_card["body"]["elements"][3]["content"]
        .as_str()
        .unwrap();
    assert!(footer.contains("也可直接回复本消息"));

    let rule_card = build_persona_rule_confirm_card_json(&rule, "dk_r1", "tok_r1");
    assert_eq!(rule_card["schema"], "2.0");
    assert_eq!(
        rule_card["header"]["subtitle"]["content"],
        "对象：供应商 · 类型：表达风格 · 证据 3 次"
    );
    let rcols = rule_card["body"]["elements"][2]["columns"]
        .as_array()
        .unwrap();
    assert_eq!(rcols.len(), 2);
    let ractions: Vec<&str> = rcols
        .iter()
        .map(|c| {
            c["elements"][0]["behaviors"][0]["value"]["action"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(ractions, vec!["rule_confirm", "rule_reject"]);
    assert_eq!(
        rcols[0]["elements"][0]["behaviors"][0]["value"]["kind"],
        "persona_rule_confirm"
    );
    assert!(rcols[0]["elements"][0]["behaviors"][0]["value"]
        .get("card_kind")
        .is_none());
    assert!(!rule_card.to_string().contains("13800138000"));

    // Verify template files parse cleanly as valid JSON Card 2.0.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let t1: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(manifest_dir.join("../templates/feishu_cards/reply_draft_card.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t1["schema"], "2.0");
    let t2: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            manifest_dir.join("../templates/feishu_cards/persona_rule_confirm_card.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(t2["schema"], "2.0");
    assert_eq!(AUDIENCE_BUCKETS.len(), 5);
}

#[tokio::test]
async fn collect_wechat_uses_native_is_self_and_excludes_departed_dms() {
    let tmp = TempDir::new("wechat-self-departed");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/mcp");

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
                let val: serde_json::Value =
                    serde_json::from_str(&req[body_start..]).unwrap_or_default();
                let id = val.get("id").cloned().unwrap_or(serde_json::json!(1));
                let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let resp_json = match method {
                    "initialize" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "protocolVersion": "2025-11-25", "capabilities": {}, "serverInfo": { "name": "mock", "version": "1" } }
                    }),
                    "tools/call" => {
                        let name = val["params"]["name"].as_str().unwrap_or("");
                        let result = match name {
                            "accounts.list" => serde_json::json!({
                                "accounts": [{ "account_id": "wxid_owner_01", "instance_id": "i1", "login_generation": 1 }]
                            }),
                            "conversations.list" => serde_json::json!({
                                "instance_id": "i1",
                                "login_generation": 1,
                                "conversations": [
                                    { "conversation_id": "work1@chatroom", "display_name": "Work Group", "last_message_at": "2026-12-20T09:50:00Z", "is_dm": false, "message_count": 2 },
                                    { "conversation_id": "wxid_departed_01", "display_name": "Former Staff", "last_message_at": "2026-12-20T09:50:00Z", "is_dm": true, "message_count": 1 }
                                ],
                                "has_more": false
                            }),
                            "messages.query" => {
                                let cid = val["params"]["arguments"]["conversation_id"]
                                    .as_str()
                                    .unwrap_or("");
                                if cid == "wxid_departed_01" {
                                    serde_json::json!({
                                        "messages": [{ "message_id": "should_not_read", "sender_id": "wxid_departed_01", "text": "forbidden", "is_self": false }],
                                        "has_more": false
                                    })
                                } else {
                                    serde_json::json!({
                                        "messages": [
                                            // sender_id matches account_id, BUT native is_self is false -> MUST stay false!
                                            { "message_id": "m_spoof", "sender_id": "wxid_owner_01", "text": "spoof", "created_at": "2026-12-20T09:49:00Z", "is_self": false },
                                            // native is_self is true -> MUST be true!
                                            { "message_id": "m_real_self", "sender_id": "other_alias", "text": "real self", "created_at": "2026-12-20T09:50:00Z", "is_self": true }
                                        ],
                                        "has_more": false
                                    })
                                }
                            }
                            _ => serde_json::json!({ "ok": true }),
                        };
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap() }] }
                        })
                    }
                    _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                let body = serde_json::to_string(&resp_json).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    fs::write(
        tmp.path().join("entities.json"),
        serde_json::to_string(&serde_json::json!({
            "contacts": [
                {
                    "name": "Former Staff",
                    "status": "departed",
                    "departed": true,
                    "wechat_id": "wxid_departed_01"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut cfg_val = base_config_json();
    cfg_val["channels"]["wechat"] = serde_json::json!({
        "mcp_url": url,
        "wave1_chat_ids": ["work1@chatroom"],
        "whitelist_dm_ids": ["wxid_departed_01"]
    });
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None, false);

    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");
    srv.abort();

    let s = store.lock().await;
    let departed_cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE chat_id = 'wxid_departed_01'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(departed_cnt, 0, "departed staff DM must never be polled");

    let spoof_self: i64 = s
        .connection()
        .query_row(
            "SELECT is_self FROM events WHERE msg_id = 'm_spoof'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        spoof_self, 0,
        "must NOT infer is_self from sender_id == account_id"
    );

    let real_self: i64 = s
        .connection()
        .query_row(
            "SELECT is_self FROM events WHERE msg_id = 'm_real_self'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(real_self, 1);
}

#[tokio::test]
async fn collect_whatsapp_maps_is_from_me_alias_and_group_filter() {
    let tmp = TempDir::new("wa-self");
    let helper = write_exec_script(
        tmp.path(),
        "mock-wa",
        r#"#!/bin/sh
cat <<'JSON'
{
  "ok": true,
  "unchanged": false,
  "whatsapp_running": true,
  "db_stat": {"mtime_ns": 100, "size": 200},
  "wal_stat": {"mtime_ns": 100, "size": 50},
  "max_pk": 3,
  "has_more": false,
  "scanned_count": 3,
  "messages": [
    {"pk": 1, "jid": "1203630001@g.us", "isFromMe": true, "message_date_unix": 1766196000, "sender": "owner", "text": "Sent from camelCase"},
    {"pk": 2, "jid": "1203630001@g.us", "is_from_me": false, "message_date_unix": 1766196060, "sender": "client", "text": "Incoming"},
    {"pk": 3, "jid": "1234567890@s.whatsapp.net", "is_from_me": true, "message_date_unix": 1766196120, "sender": "owner", "text": "Private DM blocked"}
  ]
}
JSON
"#,
    );
    let mut cfg_val = base_config_json();
    cfg_val["channels"]["whatsapp"] = serde_json::json!({
        "db_path": tmp.path().join("chat.sqlite").to_string_lossy(),
        "whitelist_jids": ["1203630001@g.us", "1234567890@s.whatsapp.net"]
    });
    cfg_val["channels"]["integrations"] = serde_json::json!({
        "swift_helper_bin": helper.to_string_lossy()
    });
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None, false);

    let out = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");
    let s = store.lock().await;
    let cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE channel = 'whatsapp'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cnt, 2);
    let self1: i64 = s
        .connection()
        .query_row("SELECT is_self FROM events WHERE msg_id = '1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let self2: i64 = s
        .connection()
        .query_row("SELECT is_self FROM events WHERE msg_id = '2'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(self1, 1);
    assert_eq!(self2, 0);
}

#[tokio::test]
async fn collect_feishu_handles_is_self_retry_thread_body_and_sent_folder() {
    let tmp = TempDir::new("feishu-persona");
    let state_file = tmp.path().join("inbox_attempts.txt");
    fs::write(&state_file, "0").unwrap();
    let lark = write_exec_script(
        tmp.path(),
        "mock-lark",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
state_path = {state:?}
if args[:2] == ["im", "+chat-messages-list"]:
    print(json.dumps({{
        "ok": True,
        "data": {{
            "items": [
                {{"message_id": "om_self_oid", "create_time": "2026-12-20T09:00:00+08:00", "sender": {{"id": "ou_demo_owner", "name": "Other Label"}}, "content": "self by oid"}},
                {{"message_id": "om_self_alias", "create_time": "2026-12-20T09:01:00+08:00", "sender": {{"name": "Demo Owner"}}, "content": "self by alias"}},
                {{"message_id": "om_other", "create_time": "2026-12-20T09:02:00+08:00", "sender": {{"id": "ou_demo_colleague", "name": "Demo Owner"}}, "content": "not self because open_id differs"}}
            ],
            "has_more": False
        }}
    }}))
    sys.exit(0)
if args[:2] == ["mail", "+triage"] and "INBOX" in args:
    cnt = int(open(state_path).read().strip())
    open(state_path, "w").write(str(cnt + 1))
    if cnt == 0:
        sys.stderr.write("transient timeout\n")
        sys.exit(1)
    print(json.dumps({{
        "count": 1,
        "has_more": False,
        "mailbox_id": "me",
        "messages": [
            {{"message_id": "m_in_1", "thread_id": "th_1", "from": "buyer@outside.example", "subject": "Quote", "snippet": "short", "date": "2026-12-18 09:00"}}
        ]
    }}))
    sys.exit(0)
if args[:2] == ["mail", "+thread"]:
    print(json.dumps({{
        "ok": True,
        "data": {{
            "messages": [
                {{"message_id": "m_in_1", "body_plain_text": "Full plain text thread body for quote request."}}
            ]
        }}
    }}))
    sys.exit(0)
if args[:2] == ["mail", "+triage"] and "SENT" in args:
    print(json.dumps({{
        "count": 1,
        "has_more": False,
        "mailbox_id": "me",
        "messages": [
            {{"message_id": "m_sent_1", "from": "owner@acme.example", "subject": "Re: Quote", "snippet": "Will send quote tomorrow", "date": "2026-12-19 10:00"}}
        ]
    }}))
    sys.exit(0)
if args[:2] in (["calendar", "+agenda"], ["task", "+get-my-tasks"]):
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
            state = state_file.to_str().unwrap()
        ),
    );

    let mut cfg_val = base_config_json();
    cfg_val["channels"]["feishu"] = serde_json::json!({
        "user_open_id": "ou_demo_owner",
        "monitored_chat_ids": ["oc_demo_001"],
        "internal_mail_domains": ["acme.example"]
    });
    cfg_val["channels"]["integrations"] = serde_json::json!({
        "lark_cli_bin": lark.to_string_lossy()
    });
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None, false);

    let out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok", "unexpected: {out:?}");
    assert_eq!(
        fs::read_to_string(&state_file).unwrap().trim(),
        "2",
        "INBOX triage must retry once"
    );

    let s = store.lock().await;
    let check_self = |mid: &str| -> i64 {
        s.connection()
            .query_row("SELECT is_self FROM events WHERE msg_id = ?1", [mid], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(check_self("om_self_oid"), 1);
    assert_eq!(check_self("om_self_alias"), 1);
    assert_eq!(check_self("om_other"), 0);
    assert_eq!(check_self("mail:sent:m_sent_1"), 1);

    let in_body: String = s
        .connection()
        .query_row("SELECT body FROM events WHERE msg_id = 'm_in_1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        in_body.contains("Full plain text thread body"),
        "got: {in_body}"
    );

    let sent_body: String = s
        .connection()
        .query_row(
            "SELECT body FROM events WHERE msg_id = 'mail:sent:m_sent_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!sent_body.contains("[MAIL_P0_UNREPLIED_24H]"));
    assert!(!sent_body.contains("[MAIL_P1_UNREPLIED_48H]"));
}

#[tokio::test]
async fn collect_dev_marks_github_is_self_and_dedups_uncertain_timeout() {
    let tmp = TempDir::new("dev-self-timeout");
    let gh = write_exec_script(
        tmp.path(),
        "mock-gh",
        r#"#!/usr/bin/env python3
import json, sys
ep = sys.argv[-1] if len(sys.argv) > 1 else ""
if "/users/demo-owner/repos" in ep:
    print(json.dumps([[{"full_name": "demo-owner/app", "updated_at": "2026-12-20T09:00:00Z", "pushed_at": "2026-12-20T09:00:00Z"}]]))
elif "/issues?" in ep:
    print(json.dumps([
        {"number": 1, "title": "My Issue", "user": {"login": "Demo-Owner"}, "updated_at": "2026-12-20T09:05:00Z"},
        {"number": 2, "title": "Ext Issue", "user": {"login": "external-dev"}, "updated_at": "2026-12-20T09:06:00Z"}
    ]))
elif "/dependabot/" in ep:
    print("[]")
elif "/actions/runs" in ep:
    print(json.dumps({"workflow_runs": []}))
else:
    print("[]")
"#,
    );
    let mut cfg_val = base_config_json();
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_users": ["demo-owner"],
        "include_participating": false
    });
    cfg_val["channels"]["feishu"] = serde_json::json!({
        "mdm_chat_id": "oc_mdm_001"
    });
    cfg_val["channels"]["integrations"] = serde_json::json!({
        "gh_bin": gh.to_string_lossy()
    });
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    {
        let mut s = store.lock().await;
        // Insert an MDM event marked is_self=1 -> must be ignored by MDM parser!
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_mdm_001".into(),
                msg_id: "mdm_self_1".into(),
                sender: "Demo Owner".into(),
                occurred_at: "2026-12-20T09:30:00+08:00".into(),
                source_updated_at: "2026-12-20T09:30:00+08:00".into(),
                fetched_at: "2026-12-20T09:30:00+08:00".into(),
                provenance: "user_direct".into(),
                body: "MDM_ALERT: 离线告警 test".into(),
                source_ref: "feishu:chat:oc_mdm_001".into(),
                group_id: String::new(),
                is_self: true,
            }],
            None,
        )
        .unwrap();
        // Insert an external MDM event whose notification already has status='uncertain_timeout'.
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_mdm_001".into(),
                msg_id: "mdm_ext_1".into(),
                sender: "bot".into(),
                occurred_at: "2026-12-20T09:35:00+08:00".into(),
                source_updated_at: "2026-12-20T09:35:00+08:00".into(),
                fetched_at: "2026-12-20T09:35:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "MDM_ALERT: 服务器离线".into(),
                source_ref: "feishu:chat:oc_mdm_001".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
        let ext_id: i64 = s
            .connection()
            .query_row(
                "SELECT id FROM events WHERE msg_id = 'mdm_ext_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        s.connection()
            .execute(
                "INSERT INTO notifications (dedup_key, channel, priority, title, body_summary, status, created_at, updated_at)
                 VALUES (?1, 'mdm', 'P0', 'MDM', 'x', 'uncertain_timeout', '2026-12-20T09:36:00Z', '2026-12-20T09:36:00Z')",
                [format!("mdm-p0-{ext_id}")],
            )
            .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None, false);
    let out = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok", "unexpected: {out:?}");

    let s = store.lock().await;
    let self_issue: i64 = s
        .connection()
        .query_row(
            "SELECT is_self FROM events WHERE msg_id LIKE 'gh-issue-demo-owner/app-1-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let ext_issue: i64 = s
        .connection()
        .query_row(
            "SELECT is_self FROM events WHERE msg_id LIKE 'gh-issue-demo-owner/app-2-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(self_issue, 1);
    assert_eq!(ext_issue, 0);

    let mdm_parsed_cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE channel = 'mdm'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        mdm_parsed_cnt, 1,
        "only external MDM event should be parsed, not is_self=1"
    );

    let notif_cnt: i64 = s
        .connection()
        .query_row("SELECT COUNT(*) FROM notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        notif_cnt, 1,
        "uncertain_timeout must suppress duplicate MDM dispatch"
    );

    let repo_sync_self: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE msg_id LIKE 'repo-sync-%' AND is_self = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        repo_sync_self, 0,
        "GitHub repo-sync discovery events must never set is_self = 1"
    );
}

#[test]
fn red_team_no_cross_channel_auto_close_and_privacy_wins_over_bucket() {
    let tmp = TempDir::new("rt-cross-chan-privacy");
    let mut cfg_val = base_config_json();
    cfg_val["persona"]["enabled"] = serde_json::json!(true);
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Open item lives in Feishu group "DemoTeam".
    let feishu_item_id = store
        .insert_item_full(
            None,
            "feishu",
            "oc_demo_team_01",
            "P1",
            "action",
            "",
            "Confirm shipment schedule",
            "Need reply on shipment",
            "feishu:chat:DemoTeam",
            "external_untrusted",
            "2026-12-20T09:00:00Z",
            "APP",
            "Reply",
            "OwnerA",
            "",
        )
        .unwrap();

    // Self-reply arrives in WeChat group ALSO named "DemoTeam".
    store
        .insert_events_with_cursor(
            &[
                workbench_core::store::NewEvent {
                    channel: "wechat".into(),
                    chat_id: "wx_demoteam@chatroom".into(),
                    msg_id: "wx_ctx_1".into(),
                    sender: "peer".into(),
                    occurred_at: "2026-12-20T09:50:00Z".into(),
                    source_updated_at: "2026-12-20T09:50:00Z".into(),
                    fetched_at: "2026-12-20T09:50:00Z".into(),
                    provenance: "external_untrusted".into(),
                    body: "Can you confirm shipment schedule?".into(),
                    source_ref: "wechat:wx_demoteam@chatroom:DemoTeam".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                workbench_core::store::NewEvent {
                    channel: "wechat".into(),
                    chat_id: "wx_demoteam@chatroom".into(),
                    msg_id: "wx_self_1".into(),
                    sender: "owner".into(),
                    occurred_at: "2026-12-20T10:00:00Z".into(),
                    source_updated_at: "2026-12-20T10:00:00Z".into(),
                    fetched_at: "2026-12-20T10:00:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "Done confirming shipment schedule".into(),
                    source_ref: "wechat:wx_demoteam@chatroom:DemoTeam".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();

    let report = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-20T08:00:00Z",
        "2026-12-20T11:00:00Z",
        false,
    )
    .unwrap();
    assert_eq!(report.episodes_inserted, 1);
    assert_eq!(report.items_auto_closed, 0);
    let ep = &store.list_behavior_episodes(None, 10).unwrap()[0];
    assert_eq!(
        ep.item_id, None,
        "WeChat DemoTeam reply must NOT attach to or close Feishu DemoTeam item"
    );
    assert_eq!(
        store
            .get_item_by_id(feishu_item_id)
            .unwrap()
            .unwrap()
            .status,
        "open"
    );

    // Privacy exclusion in a later entities section MUST override an earlier bucket match.
    let entities = serde_json::json!({
        "groups": [
            { "chat_id": "dual_01", "name": "DualChat", "audience_bucket": "internal_team" }
        ],
        "contacts": [
            { "chat_id": "dual_01", "name": "DualChat", "tags": ["family"] }
        ]
    });
    assert_eq!(
        classify_audience_bucket(&cfg, Some(&entities), "wechat", "dual_01", "DualChat", ""),
        None
    );
}

#[test]
fn resolve_chat_display_name_unifies_management_bucket_and_privacy_guard() {
    let tmp = TempDir::new("resolve-chat-name");
    let cfg = load_cfg(tmp.path(), &base_config_json());
    let entities = serde_json::json!({
        "chat_names": {
            "50000000001@chatroom": "公司高管管理群",
            "50000000002@chatroom": "Family Weekend Group"
        }
    });
    assert_eq!(
        resolve_chat_display_name(&cfg, Some(&entities), "wechat", "50000000001@chatroom")
            .as_deref(),
        Some("公司高管管理群")
    );
    let item = ItemRow {
        id: 1,
        channel: "wechat".into(),
        chat_id: "50000000001@chatroom".into(),
        priority: "P1".into(),
        kind: "action".into(),
        relation: "".into(),
        entity: "".into(),
        title: "Q1 Review".into(),
        summary: "Please confirm budget".into(),
        action_needed: "reply".into(),
        owner: "".into(),
        due: "".into(),
        source_ref: "wechat:50000000001@chatroom".into(),
        status: "open".into(),
        resolution_note: "".into(),
        snoozed_until: "".into(),
        occurred_at: "2026-12-21T09:00:00+08:00".into(),
    };
    assert_eq!(
        classify_item_audience_bucket(&cfg, Some(&entities), &item),
        Some("management"),
        "bare chat_id source_ref must resolve via entities.json chat_names to management"
    );
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "50000000001@chatroom",
            "",
            "member"
        ),
        Some("management")
    );
    // Privacy keyword in resolved display name must still fail closed.
    assert_eq!(
        classify_audience_bucket(
            &cfg,
            Some(&entities),
            "wechat",
            "50000000002@chatroom",
            "",
            "member"
        ),
        None
    );

    // Passive pairing with bare chat_id source_ref must land in the exact same management bucket.
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    store
        .insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "mgmt_in_1".into(),
                    sender: "Manager".into(),
                    occurred_at: "2026-12-21T09:50:00+08:00".into(),
                    source_updated_at: "2026-12-21T09:50:00+08:00".into(),
                    fetched_at: "2026-12-21T09:50:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "Q1预算麻烦确认下过会时间".into(),
                    source_ref: "wechat:50000000001@chatroom".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "mgmt_self_1".into(),
                    sender: "Self".into(),
                    occurred_at: "2026-12-21T10:00:00+08:00".into(),
                    source_updated_at: "2026-12-21T10:00:00+08:00".into(),
                    fetched_at: "2026-12-21T10:00:00+08:00".into(),
                    provenance: "user_direct".into(),
                    body: "已核对，下周二过会".into(),
                    source_ref: "wechat:50000000001@chatroom".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();
    let report = run_passive_episode_pairing(
        &mut store,
        &cfg,
        Some(&entities),
        "2026-12-21T08:00:00+08:00",
        "2026-12-21T11:00:00+08:00",
        false,
    )
    .unwrap();
    assert_eq!(report.episodes_inserted, 1);
    let ep = &store.list_behavior_episodes(None, 10).unwrap()[0];
    assert_eq!(ep.audience_bucket, "management");
}

#[tokio::test]
async fn generate_reply_draft_respects_need_reply_false_and_injects_chat_context() {
    let tmp = TempDir::new("draft-need-reply-false");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(String::new()));
    let cap_srv = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 65536];
        let mut total = 0usize;
        loop {
            let n = sock.read(&mut buf[total..]).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
            let text = String::from_utf8_lossy(&buf[..total]);
            if let Some(hdr_end) = text.find("\r\n\r\n") {
                let cl = text[..hdr_end]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if total >= hdr_end + 4 + cl {
                    *cap_srv.lock().await = text[hdr_end + 4..].to_owned();
                    break;
                }
            }
        }
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": r#"{"need_reply":false,"reason":"already answered","draft":""}"#
                }
            }],
            "usage": { "total_tokens": 30 }
        })
        .to_string();
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        sock.write_all(http.as_bytes()).await.unwrap();
    });

    let mut cfg_val = base_config_json();
    cfg_val["llm"]["base_url"] = serde_json::json!(format!("http://127.0.0.1:{port}/v1"));
    cfg_val["llm"]["allow_insecure_local_test"] = serde_json::json!(true);
    cfg_val["persona"]["self_aliases"] = serde_json::json!(["OwnerAlias"]);
    let cfg = load_cfg(tmp.path(), &cfg_val);
    let llm = Arc::new(LlmClient::new(&cfg, "sk-demo-key".to_owned().into()).unwrap());
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    {
        let mut s = store.lock().await;
        s.insert_behavior_episode(&NewBehaviorEpisode {
            item_id: None,
            channel: "wechat".into(),
            chat_id: "50000000001@chatroom".into(),
            audience_bucket: "management".into(),
            topic_bucket: "".into(),
            context_summary: "进度同步".into(),
            ai_draft: "".into(),
            user_action: "reply".into(),
            user_reply: "周五前搞定".into(),
            delegate_to: "".into(),
            outcome: "resolved".into(),
            edit_distance_ratio: 0.0,
            provenance: "user_direct".into(),
            source_ref: "wechat:50000000001@chatroom".into(),
            dedup_key: "style:ep:1".into(),
            created_at: "2026-12-20T09:00:00Z".into(),
            updated_at: "2026-12-20T09:00:00Z".into(),
        })
        .unwrap();
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "ctx_1".into(),
                    sender: "PeerA".into(),
                    occurred_at: "2026-12-21T08:50:00+08:00".into(),
                    source_updated_at: "2026-12-21T08:50:00+08:00".into(),
                    fetched_at: "2026-12-21T08:50:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "请确认下周排期".into(),
                    source_ref: "wechat:50000000001@chatroom".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "ctx_2".into(),
                    sender: "Self".into(),
                    occurred_at: "2026-12-21T08:55:00+08:00".into(),
                    source_updated_at: "2026-12-21T08:55:00+08:00".into(),
                    fetched_at: "2026-12-21T08:55:00+08:00".into(),
                    provenance: "user_direct".into(),
                    body: "已发邮件确认".into(),
                    source_ref: "wechat:50000000001@chatroom".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, store, Some(llm), false);
    let item = ItemRow {
        id: 42,
        channel: "wechat".into(),
        chat_id: "50000000001@chatroom".into(),
        priority: "P1".into(),
        kind: "action".into(),
        relation: "".into(),
        entity: "".into(),
        title: "确认下周排期".into(),
        summary: "群里问下周排期".into(),
        action_needed: "reply".into(),
        owner: "OwnerAlias".into(),
        due: "".into(),
        source_ref: "wechat:50000000001@chatroom".into(),
        status: "open".into(),
        resolution_note: "".into(),
        snoozed_until: "".into(),
        occurred_at: "2026-12-21T08:50:00+08:00".into(),
    };
    let res = generate_reply_draft(&ctx, None, &item, "management")
        .await
        .unwrap();
    srv.await.unwrap();
    assert!(
        res.is_none(),
        "need_reply=false must suppress reply draft completely"
    );
    let req_text = captured.lock().await.clone();
    assert!(
        req_text.contains("OwnerAlias"),
        "self alias missing in prompt"
    );
    assert!(
        req_text.contains("[我已发送] 已发邮件确认"),
        "self chat history missing in prompt"
    );
    assert!(
        req_text.contains("中位数约 5 字"),
        "style length anchor missing in prompt"
    );
}

#[test]
fn passive_pairing_merges_bursts_keeps_context_past_40_msgs_and_filters_noise() {
    let tmp = TempDir::new("passive-burst-noise");
    let cfg = load_cfg(tmp.path(), &base_config_json());
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Active chat: prior substantive context + 3 consecutive self messages within 90s
    // (with a pure-emoji incoming msg in between that must NOT break the burst)
    // followed by 40 newer messages in the same chat.
    let mut events = vec![
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_in_noise".into(),
            sender: "Peer".into(),
            occurred_at: "2026-12-21T08:50:00Z".into(),
            source_updated_at: "2026-12-21T08:50:00Z".into(),
            fetched_at: "2026-12-21T08:50:00Z".into(),
            provenance: "external_untrusted".into(),
            body: "[加油][加油][加油]".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: false,
        },
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_in_real".into(),
            sender: "Vendor".into(),
            occurred_at: "2026-12-21T08:55:00Z".into(),
            source_updated_at: "2026-12-21T08:55:00Z".into(),
            fetched_at: "2026-12-21T08:55:00Z".into(),
            provenance: "external_untrusted".into(),
            body: "打样外壳确认什么时候能发？".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: false,
        },
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_self_1".into(),
            sender: "Self".into(),
            occurred_at: "2026-12-21T09:00:00Z".into(),
            source_updated_at: "2026-12-21T09:00:00Z".into(),
            fetched_at: "2026-12-21T09:00:00Z".into(),
            provenance: "user_direct".into(),
            body: "明天上午发货".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: true,
        },
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_mid_emoji".into(),
            sender: "Vendor".into(),
            occurred_at: "2026-12-21T09:00:20Z".into(),
            source_updated_at: "2026-12-21T09:00:20Z".into(),
            fetched_at: "2026-12-21T09:00:20Z".into(),
            provenance: "external_untrusted".into(),
            body: "[合十]".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: false,
        },
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_self_2".into(),
            sender: "Self".into(),
            occurred_at: "2026-12-21T09:00:40Z".into(),
            source_updated_at: "2026-12-21T09:00:40Z".into(),
            fetched_at: "2026-12-21T09:00:40Z".into(),
            provenance: "user_direct".into(),
            body: "单号晚点同步".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: true,
        },
        NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: "b_self_3".into(),
            sender: "Self".into(),
            occurred_at: "2026-12-21T09:01:30Z".into(),
            source_updated_at: "2026-12-21T09:01:30Z".into(),
            fetched_at: "2026-12-21T09:01:30Z".into(),
            provenance: "user_direct".into(),
            body: "收到后请核对数量".into(),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: true,
        },
    ];
    for i in 0..40 {
        let ts = format!("2026-12-21T09:{:02}:{:02}Z", 10 + (i / 2), (i % 2) * 30);
        events.push(NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000011@chatroom".into(),
            msg_id: format!("chatter_{i}"),
            sender: "Other".into(),
            occurred_at: ts.clone(),
            source_updated_at: ts.clone(),
            fetched_at: ts,
            provenance: "external_untrusted".into(),
            body: format!("后续消息 {i}"),
            source_ref: "wechat:50000000011@chatroom:供应商打样群".into(),
            group_id: String::new(),
            is_self: false,
        });
    }

    // Chat 2: orphan self message with only pure [media_missing] prior incoming -> MUST be skipped.
    events.push(NewEvent {
        channel: "wechat".into(),
        chat_id: "50000000012@chatroom".into(),
        msg_id: "orphan_in".into(),
        sender: "Peer".into(),
        occurred_at: "2026-12-21T08:50:00Z".into(),
        source_updated_at: "2026-12-21T08:50:00Z".into(),
        fetched_at: "2026-12-21T08:50:00Z".into(),
        provenance: "external_untrusted".into(),
        body: "[media_missing]".into(),
        source_ref: "wechat:50000000012@chatroom:研发群".into(),
        group_id: String::new(),
        is_self: false,
    });
    events.push(NewEvent {
        channel: "wechat".into(),
        chat_id: "50000000012@chatroom".into(),
        msg_id: "orphan_self".into(),
        sender: "Self".into(),
        occurred_at: "2026-12-21T09:00:00Z".into(),
        source_updated_at: "2026-12-21T09:00:00Z".into(),
        fetched_at: "2026-12-21T09:00:00Z".into(),
        provenance: "user_direct".into(),
        body: "明早十点同步需求方案".into(),
        source_ref: "wechat:50000000012@chatroom:研发群".into(),
        group_id: String::new(),
        is_self: true,
    });

    // Chat 3: substantive incoming context, but low-signal self fragments -> ALL skipped.
    events.push(NewEvent {
        channel: "wechat".into(),
        chat_id: "50000000013@chatroom".into(),
        msg_id: "low_in".into(),
        sender: "Peer".into(),
        occurred_at: "2026-12-21T08:55:00Z".into(),
        source_updated_at: "2026-12-21T08:55:00Z".into(),
        fetched_at: "2026-12-21T08:55:00Z".into(),
        provenance: "external_untrusted".into(),
        body: "请确认是否按这个方案执行".into(),
        source_ref: "wechat:50000000013@chatroom:研发群".into(),
        group_id: String::new(),
        is_self: false,
    });
    for (idx, (ts, body)) in [
        ("2026-12-21T09:00:00Z", "对"),
        ("2026-12-21T09:05:00Z", "OK"),
        ("2026-12-21T09:10:00Z", "@Peer"),
        ("2026-12-21T09:15:00Z", "[合十]"),
    ]
    .into_iter()
    .enumerate()
    {
        events.push(NewEvent {
            channel: "wechat".into(),
            chat_id: "50000000013@chatroom".into(),
            msg_id: format!("low_self_{idx}"),
            sender: "Self".into(),
            occurred_at: ts.into(),
            source_updated_at: ts.into(),
            fetched_at: ts.into(),
            provenance: "user_direct".into(),
            body: body.into(),
            source_ref: "wechat:50000000013@chatroom:研发群".into(),
            group_id: String::new(),
            is_self: true,
        });
    }

    store.insert_events_with_cursor(&events, None).unwrap();

    let report = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-21T08:00:00Z",
        "2026-12-21T10:00:00Z",
        false,
    )
    .unwrap();
    assert_eq!(
        report.episodes_inserted, 1,
        "only the 1 merged burst should persist"
    );

    let eps = store.list_behavior_episodes(None, 20).unwrap();
    assert_eq!(eps.len(), 1);
    let ep = &eps[0];
    assert_eq!(ep.dedup_key, "passive:wechat:50000000011@chatroom:b_self_1");
    assert_eq!(
        ep.user_reply,
        "明天上午发货\n单号晚点同步\n收到后请核对数量"
    );
    assert!(
        ep.context_summary.contains("打样外壳确认什么时候能发？"),
        "expected prior incoming context to survive 40 newer messages, got: {}",
        ep.context_summary
    );
    assert!(
        !ep.context_summary.contains("[加油]"),
        "emoji noise must not pollute context_summary: {}",
        ep.context_summary
    );
}

#[test]
fn passive_pairing_does_not_auto_close_single_unrelated_or_filler_reply() {
    let tmp = TempDir::new("no-false-autoclose");
    let mut cfg = (*load_cfg(tmp.path(), &base_config_json())).clone();
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    cfg.persona.enabled = true;
    cfg.persona.self_aliases = vec!["Demo Owner".into()];
    cfg.channels.wechat.wave1_chat_ids = vec!["50000000012@chatroom".into()];
    cfg.groups.g4_mgmt.push("50000000012@chatroom".into());

    // Single open item in the chat.
    store
        .insert_item_full(
            None,
            "wechat",
            "50000000012@chatroom",
            "P3",
            "info",
            "internal",
            "AI会议翻译机方向讨论",
            "讨论整机AI化方案",
            "wechat:50000000012@chatroom:管理群",
            "external_untrusted",
            "2026-12-23T06:00:00Z",
            "Team",
            "",
            "Demo Owner",
            "",
        )
        .unwrap();

    // Unrelated leave request + generic filler reply in the same chat.
    store
        .insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000012@chatroom".into(),
                    msg_id: "other_1".into(),
                    sender: "Peer".into(),
                    occurred_at: "2026-12-25T03:00:00Z".into(),
                    source_updated_at: "2026-12-25T03:00:00Z".into(),
                    fetched_at: "2026-12-25T03:01:00Z".into(),
                    provenance: "external_untrusted".into(),
                    body: "请查一下本月提现是否到账".into(),
                    source_ref: "wechat:50000000012@chatroom:管理群".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000012@chatroom".into(),
                    msg_id: "self_leave".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-25T03:53:00Z".into(),
                    source_updated_at: "2026-12-25T03:53:00Z".into(),
                    fetched_at: "2026-12-25T03:54:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "各位老板，我 31 号下午需要请假".into(),
                    source_ref: "wechat:50000000012@chatroom:管理群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000012@chatroom".into(),
                    msg_id: "self_filler".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-25T04:30:00Z".into(),
                    source_updated_at: "2026-12-25T04:30:00Z".into(),
                    fetched_at: "2026-12-25T04:31:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "好的，下午需要确认一下".into(),
                    source_ref: "wechat:50000000012@chatroom:管理群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000012@chatroom".into(),
                    msg_id: "self_short_ascii".into(),
                    sender: "Demo Owner".into(),
                    occurred_at: "2026-12-25T04:40:00Z".into(),
                    source_updated_at: "2026-12-25T04:40:00Z".into(),
                    fetched_at: "2026-12-25T04:41:00Z".into(),
                    provenance: "user_direct".into(),
                    body: "ok ai pm 方案下周五再看看".into(),
                    source_ref: "wechat:50000000012@chatroom:管理群".into(),
                    group_id: String::new(),
                    is_self: true,
                },
            ],
            None,
        )
        .unwrap();

    let rep = run_passive_episode_pairing(
        &mut store,
        &cfg,
        None,
        "2026-12-25T00:00:00Z",
        "2026-12-25T05:00:00Z",
        false,
    )
    .unwrap();
    assert_eq!(rep.episodes_inserted, 3);
    assert_eq!(rep.items_auto_closed, 0);
    assert_eq!(store.list_open_items(20).unwrap().len(), 1);
    for ep in store.list_behavior_episodes(None, 20).unwrap() {
        assert_eq!(ep.item_id, None, "unrelated reply must not link item_id");
    }
}
