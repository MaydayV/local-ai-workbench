#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::Store;
use workbench_core::CoreError;
use workbench_tasks::{collect_wechat, TaskContext};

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
        let path = std::env::temp_dir().join(format!("wb-b1-wx-{prefix}-{nanos}-{seq}"));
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

fn sha256_hex_16(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        let n = sock.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(hend) = header_end {
            if raw.len() >= hend + content_len {
                break;
            }
        }
    }
    if let Some(hend) = header_end {
        let end = (hend + content_len).min(raw.len());
        let headers = String::from_utf8_lossy(&raw[..hend]).to_string();
        let body = String::from_utf8_lossy(&raw[hend..end]).to_string();
        (headers, body)
    } else {
        (String::new(), String::new())
    }
}

#[derive(Debug, Clone)]
struct RecordedCall {
    tool: String,
    args: serde_json::Value,
}

#[derive(Clone)]
struct MockFileSpec {
    bytes: Vec<u8>,
    chunk_size: usize,
    source_version: String,
    use_resource_blob: bool,
    override_total_size: Option<u64>,
    mutate_version_on_second_chunk: bool,
}

#[derive(Default)]
struct StrictMcpState {
    calls: Vec<RecordedCall>,
    account_id: String,
    instance_id: String,
    login_generation: u64,
    /// `cursor_key -> page JSON` ("" for page 1)
    conv_pages: HashMap<String, serde_json::Value>,
    /// `cursor_key -> page JSON` ("" for page 1)
    tag_pages: HashMap<String, serde_json::Value>,
    tags_list_error: Option<String>,
    /// `(tag_id, cursor_key) -> page JSON`
    tag_member_pages: HashMap<(String, String), serde_json::Value>,
    tags_members_error: Option<String>,
    /// `(conversation_id, cursor_key) -> page JSON`
    msg_pages: HashMap<(String, String), serde_json::Value>,
    /// `conversation_id -> error message`
    msg_errors: HashMap<String, String>,
    /// `conversation_id -> total count`
    msg_counts: HashMap<String, u64>,
    /// `media_ref -> file spec`
    files: HashMap<String, MockFileSpec>,
    /// `media_ref` entries that return an empty chunk on offset > 0 with `has_more: true, eof: false`.
    empty_second_chunk_files: HashSet<String>,
    accounts_list_error: Option<String>,
    conversations_list_error: Option<String>,
    /// If set, stream a chunked HTTP response exceeding 8 MiB for this tool name.
    oversize_body_tool: Option<String>,
    /// If true, return raw JSON-RPC response (`application/json`) instead of SSE.
    use_plain_json: bool,
}

fn validate_allowed_keys(args: &serde_json::Value, allowed: &[&str]) -> Result<(), String> {
    let Some(obj) = args.as_object() else {
        return Err("arguments must be a JSON object".into());
    };
    let set: HashSet<&str> = allowed.iter().copied().collect();
    for k in obj.keys() {
        if !set.contains(k.as_str()) {
            return Err(format!("unexpected argument key '{k}'"));
        }
    }
    Ok(())
}

fn require_non_empty_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing or empty required string argument '{key}'"))
}

fn validate_page_size(args: &serde_json::Value) -> Result<(), String> {
    if let Some(ps) = args.get("page_size") {
        let Some(n) = ps.as_u64() else {
            return Err("page_size must be a positive integer".into());
        };
        if n == 0 || n > 500 {
            return Err(format!("page_size {n} out of allowed 1..=500 range"));
        }
    }
    Ok(())
}

async fn spawn_strict_mcp_server(
    state: Arc<Mutex<StrictMcpState>>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st_ref = Arc::clone(&state);
            tokio::spawn(async move {
                let (headers, body) = read_http_request(&mut sock).await;
                if body.is_empty() {
                    return;
                }
                let headers_lower = headers.to_ascii_lowercase();
                if !headers_lower.contains("application/json")
                    || !headers_lower.contains("text/event-stream")
                {
                    let resp = "HTTP/1.1 406 Not Acceptable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if !headers_lower.contains("mcp-protocol-version: 2025-11-25") {
                    let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let rpc_id = req.get("id").cloned().unwrap_or(serde_json::json!(1));

                if method == "initialize" {
                    let init_rpc = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "strict-wechat-mcp", "version": "1.0" }
                        }
                    });
                    let sse = format!("event: message\ndata: {init_rpc}\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess_strict_001\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                if !headers_lower.contains("mcp-session-id: sess_strict_001") {
                    let err_rpc = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "error": { "code": -32001, "message": "missing Mcp-Session-Id" }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err_rpc.len(),
                        err_rpc
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                if method == "notifications/initialized" {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }

                if method != "tools/call" {
                    let err_rpc = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "error": { "code": -32601, "message": format!("unsupported method {method}") }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err_rpc.len(),
                        err_rpc
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                let tool = req
                    .pointer("/params/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let args = req
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));

                let (rpc_payload, use_plain_json, stream_oversize) = {
                    let mut st = st_ref.lock().await;
                    st.calls.push(RecordedCall {
                        tool: tool.clone(),
                        args: args.clone(),
                    });
                    let plain = st.use_plain_json;
                    if st.oversize_body_tool.as_deref() == Some(tool.as_str()) {
                        (String::new(), plain, true)
                    } else {
                        let outcome: Result<serde_json::Value, (i64, String)> = match tool.as_str() {
                        "accounts.list" => validate_allowed_keys(&args, &[])
                            .map_err(|e| (-32602, e))
                            .and_then(|()| {
                                if let Some(err) = st.accounts_list_error.clone() {
                                    return Err((-32000, err));
                                }
                                Ok(serde_json::json!({
                                    "structuredContent": {
                                        "accounts": [{
                                            "account_id": st.account_id,
                                            "instance_id": st.instance_id,
                                            "login_generation": st.login_generation
                                        }]
                                    }
                                }))
                            }),
                        "tags.list" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "cursor",
                                    "page_size",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            validate_page_size(&args)?;
                            Ok(())
                        })()
                        .map_err(|e| (-32602, e))
                        .and_then(|()| {
                            if let Some(err) = st.tags_list_error.clone() {
                                return Err((-32000, err));
                            }
                            let cursor = args
                                .get("cursor")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let page = st
                                .tag_pages
                                .get(&cursor)
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({ "tags": [], "has_more": false }));
                            Ok(serde_json::json!({ "structuredContent": page }))
                        }),
                        "tags.members" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "tag_id",
                                    "cursor",
                                    "page_size",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            let _ = require_non_empty_str(&args, "tag_id")?;
                            validate_page_size(&args)?;
                            Ok(())
                        })()
                        .map_err(|e| (-32602, e))
                        .and_then(|()| {
                            if let Some(err) = st.tags_members_error.clone() {
                                return Err((-32000, err));
                            }
                            let tag_id = args
                                .get("tag_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let cursor = args
                                .get("cursor")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let page = st
                                .tag_member_pages
                                .get(&(tag_id, cursor))
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({ "members": [], "has_more": false }));
                            Ok(serde_json::json!({ "structuredContent": page }))
                        }),
                        "conversations.list" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "cursor",
                                    "page_size",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            validate_page_size(&args)?;
                            Ok(())
                        })()
                        .map_err(|e| (-32602, e))
                        .and_then(|()| {
                            if let Some(err) = st.conversations_list_error.clone() {
                                return Err((-32000, err));
                            }
                            let cursor = args
                                .get("cursor")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let page = st.conv_pages.get(&cursor).cloned().unwrap_or_else(|| {
                                serde_json::json!({
                                    "instance_id": st.instance_id,
                                    "login_generation": st.login_generation,
                                    "conversations": [],
                                    "has_more": false
                                })
                            });
                            Ok(serde_json::json!({ "structuredContent": page }))
                        }),
                        "messages.count" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "conversation_id",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            let cid = require_non_empty_str(&args, "conversation_id")?;
                            Ok(cid.to_owned())
                        })()
                        .map_err(|e| (-32602, e))
                        .map(|cid| {
                            let cnt = *st.msg_counts.get(&cid).unwrap_or(&0);
                            serde_json::json!({ "structuredContent": { "count": cnt } })
                        }),
                        "messages.query" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "conversation_id",
                                    "cursor",
                                    "recent_count",
                                    "start_time",
                                    "end_time",
                                    "page_size",
                                    "order",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            let cid = require_non_empty_str(&args, "conversation_id")?;
                            validate_page_size(&args)?;

                            let has_cursor = args
                                .get("cursor")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| !s.is_empty());
                            let has_recent = args
                                .get("recent_count")
                                .and_then(|v| v.as_u64())
                                .is_some_and(|n| n > 0);
                            let has_range = args.get("start_time").is_some()
                                && args.get("end_time").is_some();
                            let mode_count =
                                usize::from(has_cursor) + usize::from(has_recent) + usize::from(has_range);
                            if mode_count != 1 {
                                return Err(
                                    "messages.query requires exactly one of cursor | recent_count | start_time+end_time"
                                        .into(),
                                );
                            }
                            if let Some(ord) = args.get("order").and_then(|v| v.as_str()) {
                                if !matches!(ord, "asc" | "desc") {
                                    return Err(format!("invalid order '{ord}'"));
                                }
                            }
                            Ok(cid.to_owned())
                        })()
                        .map_err(|e| (-32602, e))
                        .and_then(|cid| {
                            if let Some(err) = st.msg_errors.get(&cid).cloned() {
                                return Err((-32000, err));
                            }
                            let cursor = args
                                .get("cursor")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let page = st
                                .msg_pages
                                .get(&(cid, cursor))
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({ "messages": [], "has_more": false }));
                            Ok(serde_json::json!({ "structuredContent": page }))
                        }),
                        "messages.read_file" => (|| {
                            validate_allowed_keys(
                                &args,
                                &[
                                    "account_id",
                                    "conversation_id",
                                    "media_ref",
                                    "byte_offset",
                                    "byte_length",
                                    "allow_download",
                                    "source_version",
                                    "instance_id",
                                    "login_generation",
                                ],
                            )?;
                            let acct = require_non_empty_str(&args, "account_id")?;
                            if acct != st.account_id {
                                return Err(format!("unknown account_id {acct}"));
                            }
                            let _ = require_non_empty_str(&args, "conversation_id")?;
                            let media_ref = require_non_empty_str(&args, "media_ref")?;
                            if let Some(bl) = args.get("byte_length").and_then(|v| v.as_u64()) {
                                if bl == 0 || bl > 786_432 {
                                    return Err(format!("byte_length {bl} exceeds 786432"));
                                }
                            }
                            if args.get("allow_download").and_then(|v| v.as_bool()) == Some(true) {
                                return Err("allow_download must be false".into());
                            }
                            Ok(media_ref.to_owned())
                        })()
                        .map_err(|e| (-32602, e))
                        .and_then(|media_ref| {
                            let Some(spec) = st.files.get(&media_ref).cloned() else {
                                return Err((-32004, format!("media_ref '{media_ref}' not found")));
                            };
                            let offset = args
                                .get("byte_offset")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0) as usize;
                            let req_len = args
                                .get("byte_length")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(786_432) as usize;
                            if offset > 0 {
                                let sent_sv = args
                                    .get("source_version")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if sent_sv != spec.source_version {
                                    return Err((
                                        -32602,
                                        format!(
                                            "subsequent chunk missing matching source_version: got '{sent_sv}', expected '{}'",
                                            spec.source_version
                                        ),
                                    ));
                                }
                            }
                            if st.empty_second_chunk_files.contains(&media_ref) {
                                if offset > 0 {
                                    return Ok(serde_json::json!({
                                        "structuredContent": {
                                            "content_base64": "",
                                            "next_offset": offset,
                                            "eof": false,
                                            "has_more": true,
                                            "source_version": spec.source_version
                                        }
                                    }));
                                }
                                let end = spec.chunk_size.min(req_len).min(spec.bytes.len());
                                let b64 = encode_base64(&spec.bytes[0..end]);
                                return Ok(serde_json::json!({
                                    "structuredContent": {
                                        "content_base64": b64,
                                        "next_offset": end,
                                        "eof": false,
                                        "has_more": true,
                                        "source_version": spec.source_version
                                    }
                                }));
                            }
                            let end = (offset + spec.chunk_size.min(req_len)).min(spec.bytes.len());
                            let slice = if offset < spec.bytes.len() {
                                &spec.bytes[offset..end]
                            } else {
                                &[]
                            };
                            let eof = end >= spec.bytes.len();
                            let b64 = encode_base64(slice);
                            let sv = if offset > 0 && spec.mutate_version_on_second_chunk {
                                format!("{}_mutated", spec.source_version)
                            } else {
                                spec.source_version.clone()
                            };
                            let total_size = spec
                                .override_total_size
                                .unwrap_or(spec.bytes.len() as u64);
                            if spec.use_resource_blob {
                                Ok(serde_json::json!({
                                    "structuredContent": {
                                        "next_offset": end,
                                        "eof": eof,
                                        "has_more": !eof,
                                        "source_version": sv,
                                        "total_size": total_size
                                    },
                                    "content": [{
                                        "type": "resource",
                                        "resource": {
                                            "blob": b64,
                                            "mimeType": "application/pdf"
                                        }
                                    }]
                                }))
                            } else {
                                Ok(serde_json::json!({
                                    "structuredContent": {
                                        "content_base64": b64,
                                        "next_offset": end,
                                        "eof": eof,
                                        "has_more": !eof,
                                        "source_version": sv,
                                        "total_size": total_size
                                    }
                                }))
                            }
                        }),
                        fabricated => Err((
                            -32601,
                            format!("fabricated/unknown tool '{fabricated}' rejected"),
                        )),
                    };

                        let rpc = match outcome {
                            Ok(result) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": rpc_id,
                                "result": result
                            }),
                            Err((code, message)) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": rpc_id,
                                "error": { "code": code, "message": message }
                            }),
                        };
                        (rpc.to_string(), plain, false)
                    }
                };

                if stream_oversize {
                    // Send >8 MiB via Transfer-Encoding: chunked (no Content-Length) to exercise resp.chunk() cap.
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    if sock.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    let prefix = br#"{"jsonrpc":"2.0","id":1,"result":{"pad":""#;
                    let prefix_hdr = format!("{:x}\r\n", prefix.len());
                    if sock.write_all(prefix_hdr.as_bytes()).await.is_err()
                        || sock.write_all(prefix).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                    let block = vec![b'A'; 65_536];
                    let block_hdr = format!("{:x}\r\n", block.len());
                    // 130 * 64 KiB = 8.125 MiB > 8 MiB cap
                    for _ in 0..130 {
                        if sock.write_all(block_hdr.as_bytes()).await.is_err()
                            || sock.write_all(&block).await.is_err()
                            || sock.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                    }
                    let _ = sock.write_all(b"4\r\n\"}}\n\r\n0\r\n\r\n").await;
                    return;
                }

                let resp = if use_plain_json {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        rpc_payload.len(),
                        rpc_payload
                    )
                } else {
                    let sse = format!("event: message\ndata: {rpc_payload}\n\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, handle)
}

fn make_config(home: &Path, wechat_cfg: serde_json::Value, dry_run: bool) -> Arc<Config> {
    let val = serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": dry_run
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": false
        },
        "tasks": {
            "collect_wechat": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": dry_run }
        },
        "channels": {
            "wechat": wechat_cfg,
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001"
            },
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {}
    });
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(&val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn make_ctx(
    home: &Path,
    config: Arc<Config>,
    store: Arc<Mutex<Store>>,
    dry_run: bool,
    now: DateTime<Local>,
) -> TaskContext {
    TaskContext {
        assistant_home: home.to_path_buf(),
        config,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run,
        force_digest: false,
        now,
    }
}

/// Self-check that our strict mock rejects fabricated tools (`messages.list`, `attachments.get`).
#[tokio::test]
async fn strict_mock_rejects_fabricated_tools() {
    let state = Arc::new(Mutex::new(StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_demo".into(),
        login_generation: 1,
        ..Default::default()
    }));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let url = format!("http://127.0.0.1:{port}/mcp");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let init = client
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2025-11-25")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {} }
        }))
        .send()
        .await
        .unwrap();
    let sid = init
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    for fabricated in ["messages.list", "attachments.get", "messages.send"] {
        let resp = client
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &sid)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": fabricated, "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        let txt = resp.text().await.unwrap();
        assert!(
            txt.contains("-32601"),
            "mock must reject fabricated tool {fabricated}: {txt}"
        );
    }

    srv.abort();
}

/// (1) Multi-page `conversations.list` + multi-page `messages.query` with empty page 1 + `has_more: true`,
/// plus (2) JSON `null` fields in conversation/message don't crash, plus redacted `source_ref`.
#[tokio::test]
async fn pagination_empty_page1_null_fields_and_redacted_source_ref() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_page".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_page",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Acme Vendor 13800138000",
                    "type": "group",
                    "last_message_at": null,
                    "last_message_preview": null,
                    "unread_count": null
                }
            ],
            "has_more": true,
            "next_cursor": "conv_p2"
        }),
    );
    st.conv_pages.insert(
        "conv_p2".into(),
        serde_json::json!({
            "instance_id": "inst_page",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000002@chatroom",
                    "display_name": null,
                    "type": null,
                    "is_dm": null,
                    "tags": null,
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Page 2 chat preview",
                    "unread_count": 2
                }
            ],
            "has_more": false,
            "next_cursor": null
        }),
    );

    // Chat 1: Page 1 is EMPTY with has_more: true -> MUST continue to page 2 and page 3!
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [],
            "has_more": true,
            "next_cursor": "msg_p2"
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), "msg_p2".into()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "m_null_1",
                    "sender_name": null,
                    "sender_id": "wxid_demo_sender",
                    "created_at": "2026-12-23T08:50:00+08:00",
                    "text": null,
                    "body": null,
                    "content": "Message from page 2",
                    "attachments": null,
                    "attachment_name": null
                }
            ],
            "has_more": true,
            "next_cursor": "msg_p3"
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), "msg_p3".into()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "m_page3_1",
                    "sender_name": "Acme Rep",
                    "created_at": "2026-12-23T08:55:00+08:00",
                    "text": "Message from page 3"
                }
            ],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000002@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "m_c2_1",
                    "sender_name": "Engineer",
                    "created_at": "2026-12-23T09:00:00+08:00",
                    "body": "Chat 2 from conversations page 2"
                }
            ],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("pagination");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom", "50000000002@chatroom"]
        }),
        true,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), true, now);

    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(
        out.inserted_count, 3,
        "must collect across all conv/msg pages"
    );

    let s = store.lock().await;
    let p2 = s.search_events("Message from page 2", 10).unwrap();
    assert_eq!(p2.len(), 1);
    assert_eq!(
        p2[0].source_ref,
        "wechat:50000000001@chatroom:Acme Vendor [PHONE_1]"
    );
    assert!(!p2[0].source_ref.contains("13800138000"));
    assert_eq!(s.search_events("Message from page 3", 10).unwrap().len(), 1);
    assert_eq!(
        s.search_events("Chat 2 from conversations page 2", 10)
            .unwrap()
            .len(),
        1
    );

    let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
    assert!(
        !cur.meta_json.contains("13800138000"),
        "chat_name in meta_json must also be redacted"
    );

    // Verify paginated messages.query switched from recent_count on page 1 to cursor on page 2+.
    let calls = state.lock().await.calls.clone();
    let c1_queries: Vec<_> = calls
        .iter()
        .filter(|c| {
            c.tool == "messages.query"
                && c.args.get("conversation_id").and_then(|v| v.as_str())
                    == Some("50000000001@chatroom")
        })
        .collect();
    assert_eq!(c1_queries.len(), 3);
    assert!(c1_queries[0].args.get("recent_count").is_some());
    assert!(c1_queries[0].args.get("cursor").is_none());
    assert_eq!(
        c1_queries[1].args.get("cursor").and_then(|v| v.as_str()),
        Some("msg_p2")
    );
    assert!(c1_queries[1].args.get("recent_count").is_none());
    assert_eq!(
        c1_queries[2].args.get("cursor").and_then(|v| v.as_str()),
        Some("msg_p3")
    );

    srv.abort();
}

/// (3) `tags.list` + `tags.members` (paginated!) blocks `家人`-tagged DM even if also in a work group,
/// prevents DM bypass via `wave1_chat_ids`, and FAILS CLOSED when `tags.list` or `tags.members` errors.
#[tokio::test]
async fn tags_blacklist_blocks_family_dm_and_fails_closed_on_tag_errors() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_tags".into(),
        login_generation: 1,
        ..Default::default()
    };
    // Paginated tags.list: "家人" is on page 2!
    st.tag_pages.insert(
        String::new(),
        serde_json::json!({
            "tags": [{ "tag_id": "tag_vip", "name": "VIP客户" }],
            "has_more": true,
            "next_cursor": "tags_p2"
        }),
    );
    st.tag_pages.insert(
        "tags_p2".into(),
        serde_json::json!({
            "tags": [{ "id": "tag_family", "tag_name": "家人" }],
            "has_more": false
        }),
    );
    // Paginated tags.members: wxid_demo_family is on page 2!
    st.tag_member_pages.insert(
        ("tag_family".into(), String::new()),
        serde_json::json!({
            "members": [{ "contact_id": "wxid_demo_other_relative" }],
            "has_more": true,
            "next_cursor": "mem_p2"
        }),
    );
    st.tag_member_pages.insert(
        ("tag_family".into(), "mem_p2".into()),
        serde_json::json!({
            "members": [{ "wxid": "wxid_demo_family" }],
            "has_more": false
        }),
    );

    // Note: conversations.list has NO `tags` field (matching real live WeChat MCP!).
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_tags",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Acme Work Group",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Group update",
                    "unread_count": 1
                },
                {
                    "conversation_id": "wxid_demo_family",
                    "display_name": "Family Colleague",
                    "type": "",
                    "last_message_at": "2026-12-23T09:01:00+08:00",
                    "last_message_preview": "Private family chat",
                    "unread_count": 1
                },
                {
                    "conversation_id": "wxid_demo_partner",
                    "display_name": "Acme Partner",
                    "type": "contact",
                    "last_message_at": "2026-12-23T09:02:00+08:00",
                    "last_message_preview": "Partner work msg",
                    "unread_count": 1
                },
                {
                    "conversation_id": "wxid_demo_smuggled_in_wave1",
                    "display_name": "Unwhitelisted DM",
                    "type": "",
                    "last_message_at": "2026-12-23T09:03:00+08:00",
                    "last_message_preview": "Must never scan",
                    "unread_count": 1
                }
            ],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "grp_m1",
                "sender_name": "Family Colleague",
                "sender_id": "wxid_demo_family",
                "created_at": "2026-12-23T09:00:00+08:00",
                "text": "Work group message allowed"
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("wxid_demo_partner".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "dm_m1",
                "sender_name": "Acme Partner",
                "created_at": "2026-12-23T09:02:00+08:00",
                "text": "Allowed work DM"
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("wxid_demo_family".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "fam_m1",
                "sender_name": "Family Colleague",
                "created_at": "2026-12-23T09:01:00+08:00",
                "text": "PRIVATE_SECRET_MUST_NEVER_BE_READ"
            }],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("tags");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom", "wxid_demo_smuggled_in_wave1"],
            "whitelist_dm_ids": ["wxid_demo_family", "wxid_demo_partner"],
            "excluded_tags": ["家人"]
        }),
        true,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), true, now);

    // Part A: Family DM blocked, smuggled DM blocked, work group & partner DM allowed.
    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out.inserted_count, 2);

    {
        let calls = state.lock().await.calls.clone();
        let queried_chats: HashSet<String> = calls
            .iter()
            .filter(|c| c.tool == "messages.query" || c.tool == "messages.count")
            .filter_map(|c| {
                c.args
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .collect();
        assert!(queried_chats.contains("50000000001@chatroom"));
        assert!(queried_chats.contains("wxid_demo_partner"));
        assert!(!queried_chats.contains("wxid_demo_family"));
        assert!(!queried_chats.contains("wxid_demo_smuggled_in_wave1"));
    }

    // Part B: tags.list errors -> FAIL CLOSED, 0 messages queried!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        s.tags_list_error = Some("tag database unavailable".into());
    }
    let tmp_err = TempDir::new("tags-err");
    let cfg_err = make_config(
        tmp_err.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"],
            "whitelist_dm_ids": ["wxid_demo_partner"],
            "excluded_tags": ["家人"]
        }),
        true,
    );
    let store_err = Arc::new(Mutex::new(
        Store::open(&tmp_err.path().join("assistant.db")).unwrap(),
    ));
    let ctx_err = make_ctx(tmp_err.path(), cfg_err, Arc::clone(&store_err), true, now);
    let err = collect_wechat::run(&ctx_err).await;
    assert!(err.is_err(), "tags.list error must fail closed");
    {
        let calls = state.lock().await.calls.clone();
        assert!(
            calls
                .iter()
                .all(|c| c.tool != "messages.query" && c.tool != "messages.count"),
            "must not query any messages when tags.list fails closed: {calls:?}"
        );
    }

    // Part C: tags.members errors -> FAIL CLOSED, 0 messages queried!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        s.tags_list_error = None;
        s.tags_members_error = Some("tag members lookup failed".into());
    }
    let err2 = collect_wechat::run(&ctx_err).await;
    assert!(err2.is_err(), "tags.members error must fail closed");
    {
        let calls = state.lock().await.calls.clone();
        assert!(
            calls
                .iter()
                .all(|c| c.tool != "messages.query" && c.tool != "messages.count"),
            "must not query any messages when tags.members fails closed: {calls:?}"
        );
    }

    srv.abort();
}

/// (4) Empty whitelist fails closed (skipped, 0 MCP requests, 0 messages fetched).
#[tokio::test]
async fn empty_whitelist_fails_closed_with_zero_fetches() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_empty".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_empty",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "50000000099@chatroom",
                "display_name": "Unregistered Chat",
                "type": "group",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "Should never be read",
                "unread_count": 5
            }],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("empty-wl");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": [],
            "wave2_chat_ids": [],
            "wave3_chat_ids": [],
            "whitelist_dm_ids": []
        }),
        true,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), true, now);

    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out.status, "skipped");
    assert_eq!(out.fetched_count, 0);
    assert_eq!(out.inserted_count, 0);
    assert!(
        state.lock().await.calls.is_empty(),
        "empty whitelist must fail closed before making any MCP calls"
    );

    srv.abort();
}

/// (5) Zero false-positive thrash on large chats (5000 total msgs vs 2 queried) AND
/// zero extra `messages.query`/`messages.count` calls on steady-state idle runs (plus same-second collision detection).
#[tokio::test]
async fn unchanged_chat_avoids_thrash_and_takes_zero_extra_calls() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_thrash".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_thrash",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Large Active Group",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Latest status ok",
                    "unread_count": 0
                },
                {
                    "conversation_id": "50000000002@chatroom",
                    "display_name": "Count-Bearing Group",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "All quiet",
                    "unread_count": 0,
                    "message_count": 1200
                }
            ],
            "has_more": false
        }),
    );
    st.msg_counts.insert("50000000001@chatroom".into(), 5000);
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                { "message_ref": "t_m1", "sender_name": "A", "created_at": "2026-12-23T08:59:00+08:00", "text": "Hi 1" },
                { "message_ref": "t_m2", "sender_name": "B", "created_at": "2026-12-23T09:00:00+08:00", "text": "Latest status ok" }
            ],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000002@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                { "message_ref": "t_c2_1", "sender_name": "C", "created_at": "2026-12-23T09:00:00+08:00", "text": "All quiet" }
            ],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("thrash");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom", "50000000002@chatroom"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store), false, now);

    // Run 1: initial fetch of both chats.
    let out1 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out1.inserted_count, 3);
    state.lock().await.calls.clear();

    // Run 2 (unchanged):
    // - 50000000002@chatroom (with message_count=1200): 0 messages.query AND 0 messages.count!
    // - 50000000001@chatroom (5000 real msgs vs 2 queried): calibrates real count=5000 with 0 messages.query (NO THRASH!).
    let out2 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out2.inserted_count, 0);
    {
        let calls = state.lock().await.calls.clone();
        assert!(
            calls.iter().all(|c| c.tool != "messages.query"),
            "must NOT thrash messages.query when messages.count(5000) != messages.len(2): {calls:?}"
        );
        let count_calls: Vec<_> = calls
            .iter()
            .filter(|c| c.tool == "messages.count")
            .collect();
        assert_eq!(count_calls.len(), 1);
        assert_eq!(
            count_calls[0]
                .args
                .get("conversation_id")
                .and_then(|v| v.as_str()),
            Some("50000000001@chatroom")
        );
    }
    state.lock().await.calls.clear();

    // Run 3 (unchanged, steady state): 0 messages.query AND 0 messages.count across ALL chats!
    let out3 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out3.inserted_count, 0);
    {
        let calls = state.lock().await.calls.clone();
        let tool_names: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
        assert_eq!(
            tool_names,
            vec!["accounts.list", "conversations.list"],
            "steady-state unchanged chats must make 0 messages.query and 0 messages.count calls"
        );
    }
    state.lock().await.calls.clear();

    // Run 4 (same-second collision check): ctx.now matches last_message_at second and real count bumps 5000 -> 5001!
    {
        let mut s = state.lock().await;
        s.msg_counts.insert("50000000001@chatroom".into(), 5001);
        s.msg_pages.insert(
            ("50000000001@chatroom".into(), String::new()),
            serde_json::json!({
                "messages": [
                    { "message_ref": "t_m3_same_sec", "sender_name": "B", "created_at": "2026-12-23T09:00:00+08:00", "text": "Latest status ok" }
                ],
                "has_more": false
            }),
        );
    }
    let same_sec_now = chrono::DateTime::parse_from_rfc3339("2026-12-23T09:00:00+08:00")
        .unwrap()
        .with_timezone(&Local);
    let ctx_same_sec = make_ctx(tmp.path(), cfg, Arc::clone(&store), false, same_sec_now);
    let out4 = collect_wechat::run(&ctx_same_sec).await.unwrap();
    assert_eq!(
        out4.inserted_count, 1,
        "same-second collision must detect messages.count increment and fetch new message"
    );

    srv.abort();
}

/// (6) True 3-wave separation based on `ctx.now`, preserving `wave2_last_run_at` on Wave 2 errors.
#[tokio::test]
async fn three_wave_separation_follows_ctx_now_and_retry_on_error() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_wave".into(),
        login_generation: 1,
        ..Default::default()
    };

    let set_wave_data = |s: &mut StrictMcpState, rev: u32| {
        s.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_wave",
                "login_generation": 1,
                "conversations": [
                    {
                        "conversation_id": "50000000001@chatroom",
                        "display_name": "Wave1 Core",
                        "type": "group",
                        "last_message_at": format!("2026-12-23T09:0{rev}:00+08:00"),
                        "last_message_preview": format!("w1 rev {rev}"),
                        "unread_count": rev
                    },
                    {
                        "conversation_id": "50000000002@chatroom",
                        "display_name": "Wave2 Hourly",
                        "type": "group",
                        "last_message_at": format!("2026-12-23T09:0{rev}:00+08:00"),
                        "last_message_preview": format!("w2 rev {rev}"),
                        "unread_count": rev
                    },
                    {
                        "conversation_id": "50000000003@chatroom",
                        "display_name": "Wave3 Weekly",
                        "type": "group",
                        "last_message_at": format!("2026-12-23T09:0{rev}:00+08:00"),
                        "last_message_preview": format!("w3 rev {rev}"),
                        "unread_count": rev
                    },
                    {
                        "conversation_id": "wxid_demo_partner",
                        "display_name": "Partner DM",
                        "type": "dm",
                        "last_message_at": format!("2026-12-23T09:0{rev}:00+08:00"),
                        "last_message_preview": format!("dm rev {rev}"),
                        "unread_count": rev
                    }
                ],
                "has_more": false
            }),
        );
        for (cid, prefix) in [
            ("50000000001@chatroom", "w1"),
            ("50000000002@chatroom", "w2"),
            ("50000000003@chatroom", "w3"),
            ("wxid_demo_partner", "dm"),
        ] {
            s.msg_pages.insert(
                (cid.into(), String::new()),
                serde_json::json!({
                    "messages": [{
                        "message_ref": format!("{prefix}_m_{rev}"),
                        "sender_name": "Demo",
                        "created_at": format!("2026-12-23T09:0{rev}:00+08:00"),
                        "text": format!("{prefix} body rev {rev}")
                    }],
                    "has_more": false
                }),
            );
        }
    };
    set_wave_data(&mut st, 1);

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("waves");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"],
            "wave2_chat_ids": ["50000000002@chatroom"],
            "wave3_chat_ids": ["50000000003@chatroom"],
            "whitelist_dm_ids": ["wxid_demo_partner"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let queried_chats = |calls: &[RecordedCall]| -> HashSet<String> {
        calls
            .iter()
            .filter(|c| c.tool == "messages.query")
            .filter_map(|c| {
                c.args
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .collect()
    };

    // Run 1: Wednesday 09:00 -> Wave 1 + DM + Wave 2 (first run), Wave 3 skipped (not Sunday).
    let wed_0900 = Local.with_ymd_and_hms(2026, 12, 23, 9, 0, 0).unwrap();
    let out1 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        wed_0900,
    ))
    .await
    .unwrap();
    assert_eq!(out1.inserted_count, 3);
    let q1 = queried_chats(&state.lock().await.calls);
    assert!(q1.contains("50000000001@chatroom"));
    assert!(q1.contains("50000000002@chatroom"));
    assert!(q1.contains("wxid_demo_partner"));
    assert!(!q1.contains("50000000003@chatroom"));

    // Run 2: Wednesday 09:15 (+15m) -> Wave 1 + DM run, Wave 2 skipped (< 3600s), Wave 3 skipped.
    {
        let mut s = state.lock().await;
        s.calls.clear();
        set_wave_data(&mut s, 2);
    }
    let wed_0915 = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let out2 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        wed_0915,
    ))
    .await
    .unwrap();
    assert_eq!(out2.inserted_count, 2);
    let q2 = queried_chats(&state.lock().await.calls);
    assert!(q2.contains("50000000001@chatroom"));
    assert!(q2.contains("wxid_demo_partner"));
    assert!(!q2.contains("50000000002@chatroom"));
    assert!(!q2.contains("50000000003@chatroom"));

    // Run 3: Wednesday 10:05 (+65m) -> Wave 2 is due, inject error on Wave 2 -> wave2_last_run_at must NOT advance!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        set_wave_data(&mut s, 3);
        s.msg_errors.insert(
            "50000000002@chatroom".into(),
            "transient wave2 timeout".into(),
        );
    }
    let wed_1005 = Local.with_ymd_and_hms(2026, 12, 23, 10, 5, 0).unwrap();
    let out3 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        wed_1005,
    ))
    .await
    .unwrap();
    assert_eq!(out3.status, "partial");
    assert_eq!(out3.inserted_count, 2);

    // Run 4: Wednesday 10:20 (+15m after failed Wave 2) -> Wave 2 retries immediately because last_run_at stayed at 09:00!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        s.msg_errors.remove("50000000002@chatroom");
        set_wave_data(&mut s, 4);
    }
    let wed_1020 = Local.with_ymd_and_hms(2026, 12, 23, 10, 20, 0).unwrap();
    let out4 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        wed_1020,
    ))
    .await
    .unwrap();
    assert_eq!(out4.status, "ok");
    let q4 = queried_chats(&state.lock().await.calls);
    assert!(q4.contains("50000000002@chatroom"));
    assert!(!q4.contains("50000000003@chatroom"));

    // Run 5: Sunday 2026-12-27 09:00 -> Wave 3 runs!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        set_wave_data(&mut s, 5);
    }
    let sun_0900 = Local.with_ymd_and_hms(2026, 12, 27, 9, 0, 0).unwrap();
    let out5 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        sun_0900,
    ))
    .await
    .unwrap();
    assert_eq!(out5.inserted_count, 4);
    let q5 = queried_chats(&state.lock().await.calls);
    assert!(q5.contains("50000000003@chatroom"));

    // Run 6: Same Sunday 2026-12-27 09:15 -> Wave 3 skipped (already ran today)!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        set_wave_data(&mut s, 6);
    }
    let sun_0915 = Local.with_ymd_and_hms(2026, 12, 27, 9, 15, 0).unwrap();
    let _ = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        sun_0915,
    ))
    .await
    .unwrap();
    let q6 = queried_chats(&state.lock().await.calls);
    assert!(!q6.contains("50000000003@chatroom"));

    // Run 7: Monday 2027-01-04 10:00 (> 7 days since last Wave 3 run) -> Wave 3 catch-up runs!
    {
        let mut s = state.lock().await;
        s.calls.clear();
        set_wave_data(&mut s, 7);
    }
    let next_mon = Local.with_ymd_and_hms(2027, 1, 4, 10, 0, 0).unwrap();
    let _ = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        next_mon,
    ))
    .await
    .unwrap();
    let q7 = queried_chats(&state.lock().await.calls);
    assert!(q7.contains("50000000003@chatroom"));

    srv.abort();
}

/// (7) Single-chat error records `partial` without dropping other chats or advancing `last_ok_cursor`.
#[tokio::test]
async fn single_chat_error_records_partial_preserves_cursor_and_keeps_other_chats() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_partial".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_partial",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Chat A",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "A rev 1",
                    "unread_count": 1
                },
                {
                    "conversation_id": "50000000002@chatroom",
                    "display_name": "Chat B",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "B rev 1",
                    "unread_count": 1
                }
            ],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{ "message_ref": "a1", "sender_name": "U", "created_at": "2026-12-23T09:00:00+08:00", "text": "A initial" }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000002@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{ "message_ref": "b1", "sender_name": "U", "created_at": "2026-12-23T09:00:00+08:00", "text": "B initial" }],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("partial");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom", "50000000002@chatroom"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Run 1: both chats succeed -> establishes baseline last_ok_cursor & last_ok_fetched_at.
    let t1 = Local.with_ymd_and_hms(2026, 12, 23, 9, 5, 0).unwrap();
    let out1 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        t1,
    ))
    .await
    .unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.inserted_count, 2);

    let (ok_cursor_1, ok_fetched_1) = {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "inst_partial:1");
        assert_eq!(cur.consecutive_fails, 0);
        (cur.last_ok_cursor, cur.last_ok_fetched_at)
    };

    // Run 2: login_generation advances to 2, both chats change, Chat A errors, Chat B succeeds!
    {
        let mut s = state.lock().await;
        s.login_generation = 2;
        s.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_partial",
                "login_generation": 2,
                "conversations": [
                    {
                        "conversation_id": "50000000001@chatroom",
                        "display_name": "Chat A",
                        "type": "group",
                        "last_message_at": "2026-12-23T09:15:00+08:00",
                        "last_message_preview": "A rev 2",
                        "unread_count": 2
                    },
                    {
                        "conversation_id": "50000000002@chatroom",
                        "display_name": "Chat B",
                        "type": "group",
                        "last_message_at": "2026-12-23T09:15:00+08:00",
                        "last_message_preview": "B rev 2",
                        "unread_count": 2
                    }
                ],
                "has_more": false
            }),
        );
        s.msg_errors.insert(
            "50000000001@chatroom".into(),
            "chat A failed call 13800138000".into(),
        );
        s.msg_pages.insert(
            ("50000000002@chatroom".into(), String::new()),
            serde_json::json!({
                "messages": [{ "message_ref": "b2", "sender_name": "U", "created_at": "2026-12-23T09:15:00+08:00", "text": "B survived partial error" }],
                "has_more": false
            }),
        );
    }

    let t2 = Local.with_ymd_and_hms(2026, 12, 23, 9, 20, 0).unwrap();
    let out2 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        t2,
    ))
    .await
    .unwrap();
    assert_eq!(out2.status, "partial");
    assert_eq!(out2.inserted_count, 1, "Chat B must NOT be dropped");
    assert!(out2.error_summary.contains("50000000001@chatroom"));
    assert!(
        !out2.error_summary.contains("13800138000"),
        "error summary must be redacted"
    );

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, 1);
        assert_eq!(
            cur.last_ok_cursor, ok_cursor_1,
            "last_ok_cursor must NOT advance on partial failure"
        );
        assert_eq!(
            cur.last_ok_fetched_at, ok_fetched_1,
            "last_ok_fetched_at must NOT advance on partial failure"
        );
        assert_eq!(
            s.search_events("B survived partial error", 10)
                .unwrap()
                .len(),
            1
        );
    }

    // Run 3: Chat A recovers -> retried cleanly without losing its message!
    {
        let mut s = state.lock().await;
        s.msg_errors.remove("50000000001@chatroom");
        s.msg_pages.insert(
            ("50000000001@chatroom".into(), String::new()),
            serde_json::json!({
                "messages": [{ "message_ref": "a2", "sender_name": "U", "created_at": "2026-12-23T09:15:00+08:00", "text": "A recovered cleanly" }],
                "has_more": false
            }),
        );
    }
    let t3 = Local.with_ymd_and_hms(2026, 12, 23, 9, 35, 0).unwrap();
    let out3 = collect_wechat::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), false, t3))
        .await
        .unwrap();
    assert_eq!(out3.status, "ok");
    assert_eq!(out3.inserted_count, 1);
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "ok");
        assert_eq!(cur.consecutive_fails, 0);
        assert_eq!(cur.last_ok_cursor, "inst_partial:2");
        assert_eq!(s.search_events("A recovered cleanly", 10).unwrap().len(), 1);
    }

    srv.abort();
}

/// (8) Chunked Base64 `messages.read_file` saves important attachment atomically (`0o600`, sanitized filename)
/// in live mode, rejects size-cap/version-mismatch safely, and skips download/writes in `dry_run`.
#[tokio::test]
async fn chunked_read_file_archives_important_attachments_in_live_and_skips_in_dry_run() {
    let payload: Vec<u8> = (0u8..=255).cycle().take(1500).collect();

    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_att".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_att",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "50000000001@chatroom",
                "display_name": "SK27 Hardware",
                "type": "group",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "Updated BOM attached",
                "unread_count": 2
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "att_msg_01",
                    "sender_name": "HW Lead",
                    "created_at": "2026-12-23T08:58:00+08:00",
                    "text": "Please review updated BOM",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://bom_sk27_v2",
                        "file_name": "../../etc/evil/SK27_报价_BOM.pdf",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": "att_msg_02",
                    "sender_name": "HW Lead",
                    "created_at": "2026-12-23T08:59:00+08:00",
                    "text": "Office lunch photo",
                    "attachments": [{
                        "type": "image",
                        "media_ref": "media://lunch_01",
                        "file_name": "lunch.png",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": "att_msg_03",
                    "sender_name": "HW Lead",
                    "created_at": "2026-12-23T09:00:00+08:00",
                    "text": "Oversized spec file",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://huge_spec",
                        "file_name": "huge_spec.pdf",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": "att_msg_04",
                    "sender_name": "HW Lead",
                    "created_at": "2026-12-23T09:00:30+08:00",
                    "text": "Contract mutated mid-read",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://mutating_contract",
                        "file_name": "contract_v1.pdf",
                        "availability": "ready"
                    }]
                }
            ],
            "has_more": false
        }),
    );
    st.files.insert(
        "media://bom_sk27_v2".into(),
        MockFileSpec {
            bytes: payload.clone(),
            chunk_size: 512, // 3 chunks (512 + 512 + 476)
            source_version: "sv_bom_v2".into(),
            use_resource_blob: true,
            override_total_size: None,
            mutate_version_on_second_chunk: false,
        },
    );
    st.files.insert(
        "media://huge_spec".into(),
        MockFileSpec {
            bytes: b"tiny".to_vec(),
            chunk_size: 64,
            source_version: "sv_huge".into(),
            use_resource_blob: false,
            override_total_size: Some(31 * 1024 * 1024), // > 30 MiB cap!
            mutate_version_on_second_chunk: false,
        },
    );
    st.files.insert(
        "media://mutating_contract".into(),
        MockFileSpec {
            bytes: vec![b'C'; 1024],
            chunk_size: 512,
            source_version: "sv_contract".into(),
            use_resource_blob: false,
            override_total_size: None,
            mutate_version_on_second_chunk: true,
        },
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();

    // Part A: dry_run -> MUST NOT call messages.read_file and MUST NOT write any files!
    let tmp_dry = TempDir::new("att-dry");
    let cfg_dry = make_config(
        tmp_dry.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"]
        }),
        true,
    );
    let store_dry = Arc::new(Mutex::new(
        Store::open(&tmp_dry.path().join("assistant.db")).unwrap(),
    ));
    let out_dry = collect_wechat::run(&make_ctx(
        tmp_dry.path(),
        cfg_dry,
        Arc::clone(&store_dry),
        true,
        now,
    ))
    .await
    .unwrap();
    assert_eq!(out_dry.status, "dry_run");
    assert_eq!(out_dry.inserted_count, 4);
    assert!(
        state
            .lock()
            .await
            .calls
            .iter()
            .all(|c| c.tool != "messages.read_file"),
        "dry_run must skip messages.read_file downloads"
    );
    assert!(
        !tmp_dry.path().join("attachments").exists(),
        "dry_run must not create attachments directory or write files"
    );

    // Part B: live mode -> downloads 3-chunk Base64 attachment, sanitizes filename, saves with 0o600!
    state.lock().await.calls.clear();
    let tmp_live = TempDir::new("att-live");
    let cfg_live = make_config(
        tmp_live.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"]
        }),
        false,
    );
    let store_live = Arc::new(Mutex::new(
        Store::open(&tmp_live.path().join("assistant.db")).unwrap(),
    ));
    let out_live = collect_wechat::run(&make_ctx(
        tmp_live.path(),
        cfg_live,
        Arc::clone(&store_live),
        false,
        now,
    ))
    .await
    .unwrap();
    assert_eq!(out_live.status, "ok");
    assert_eq!(out_live.inserted_count, 4);

    let chat_hash = sha256_hex_16("50000000001@chatroom");
    let expected_path = tmp_live
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash)
        .join("att_msg_01_SK27_报价_BOM.pdf");
    assert!(
        expected_path.exists(),
        "archived attachment missing at {}",
        expected_path.display()
    );
    let saved_bytes = fs::read(&expected_path).unwrap();
    assert_eq!(
        saved_bytes, payload,
        "stitched chunked Base64 bytes must match exactly"
    );
    let mode = fs::metadata(&expected_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "archived attachment must have mode 0600");

    // Oversized & version-mutated attachments must NOT have been written to disk.
    assert!(!tmp_live
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash)
        .join("att_msg_03_huge_spec.pdf")
        .exists());
    assert!(!tmp_live
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash)
        .join("att_msg_04_contract_v1.pdf")
        .exists());

    // Verify messages.read_file was called 3 times for BOM and 0 times for lunch.png.
    {
        let calls = state.lock().await.calls.clone();
        let bom_reads: Vec<_> = calls
            .iter()
            .filter(|c| {
                c.tool == "messages.read_file"
                    && c.args.get("media_ref").and_then(|v| v.as_str())
                        == Some("media://bom_sk27_v2")
            })
            .collect();
        assert_eq!(bom_reads.len(), 3, "expected 3 chunked read_file calls");
        assert_eq!(
            bom_reads[0]
                .args
                .get("byte_offset")
                .and_then(|v| v.as_u64()),
            Some(0)
        );
        assert_eq!(
            bom_reads[1]
                .args
                .get("byte_offset")
                .and_then(|v| v.as_u64()),
            Some(512)
        );
        assert_eq!(
            bom_reads[2]
                .args
                .get("byte_offset")
                .and_then(|v| v.as_u64()),
            Some(1024)
        );
        assert!(calls.iter().all(|c| {
            c.args.get("media_ref").and_then(|v| v.as_str()) != Some("media://lunch_01")
        }));
    }

    // Verify saved path note is recorded in the event body.
    {
        let s = store_live.lock().await;
        let evs = s.search_events("SK27_报价_BOM.pdf", 10).unwrap();
        assert_eq!(evs.len(), 1);
        let expected_rel =
            format!("saved=attachments/wechat/{chat_hash}/att_msg_01_SK27_报价_BOM.pdf");
        assert!(
            evs[0].body.contains(&expected_rel),
            "event body missing saved path note: {}",
            evs[0].body
        );
    }

    srv.abort();
}

/// Adversarial checks: malformed `tags.list` (missing `tags` array or truncated `has_more: true`
/// without `next_cursor`) fails closed, AND idle recovery clears stuck `consecutive_fails`.
#[tokio::test]
async fn malformed_tags_fail_closed_and_idle_recovery_clears_stuck_cursor() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_adv".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_adv",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "wxid_demo_partner",
                "display_name": "Acme Partner",
                "type": "dm",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "Hi",
                "unread_count": 0
            }],
            "has_more": false
        }),
    );
    // Missing `tags` field completely -> MUST fail closed instead of treating as empty!
    st.tag_pages.insert(String::new(), serde_json::json!({}));

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();

    let tmp = TempDir::new("adv-tags");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "whitelist_dm_ids": ["wxid_demo_partner"],
            "excluded_tags": ["家人"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store), false, now);

    assert!(
        collect_wechat::run(&ctx).await.is_err(),
        "tags.list missing 'tags' array must fail closed"
    );

    // Truncated pagination (`has_more: true` without `next_cursor`) -> MUST fail closed!
    state.lock().await.tag_pages.insert(
        String::new(),
        serde_json::json!({ "tags": [], "has_more": true, "next_cursor": null }),
    );
    assert!(
        collect_wechat::run(&ctx).await.is_err(),
        "tags.list truncated has_more=true without cursor must fail closed"
    );

    // Now supply valid empty tags and seed a stuck failing cursor matching snapshot -> idle recovers!
    {
        let mut s = state.lock().await;
        s.tag_pages.insert(
            String::new(),
            serde_json::json!({ "tags": [], "has_more": false }),
        );
        s.msg_counts.insert("wxid_demo_partner".into(), 10);
    }
    {
        let mut s = store.lock().await;
        let seeded_meta = serde_json::json!({
            "instance_id": "inst_adv",
            "login_generation": "1",
            "chat_snapshots": {
                "wxid_demo_partner": {
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Hi",
                    "unread_count": 0,
                    "message_count": 10,
                    "count_calibrated": true,
                    "chat_name": "Acme Partner"
                }
            }
        })
        .to_string();
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_wechat".into(),
                latest_event_at: "2026-12-23T09:00:00+08:00".into(),
                source_updated_at: "2026-12-23T09:00:00+08:00".into(),
                last_ok_fetched_at: "2026-12-23T09:00:00+08:00".into(),
                last_ok_cursor: "inst_adv:1".into(),
                processed_cursor: String::new(),
                writeback_status: "fail".into(),
                last_err: "prior outage".into(),
                consecutive_fails: 2,
                meta_json: seeded_meta,
            }),
        )
        .unwrap();
    }

    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(cur.consecutive_fails, 0);
        assert_eq!(cur.writeback_status, "ok");
        assert!(cur.last_err.is_empty());
        assert_eq!(cur.last_ok_cursor, "inst_adv:1");
    }

    srv.abort();
}

/// Counterexample: repeating pagination cursor MUST fail closed immediately with `CoreError::Proc`
/// across ALL 4 paginated MCP loops (`conversations.list`, `tags.list`, `tags.members`, `messages.query`).
#[tokio::test]
async fn repeating_cursor_fails_closed_across_all_four_paginated_mcp_loops() {
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();

    // (A) conversations.list repeating cursor -> Err(CoreError::Proc) in strictly 2 calls
    {
        let mut st = StrictMcpState {
            account_id: "acct_demo_001".into(),
            instance_id: "inst_loop_conv".into(),
            login_generation: 1,
            ..Default::default()
        };
        st.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_loop_conv",
                "login_generation": 1,
                "conversations": [],
                "has_more": true,
                "next_cursor": "conv_cur_repeat"
            }),
        );
        st.conv_pages.insert(
            "conv_cur_repeat".into(),
            serde_json::json!({
                "instance_id": "inst_loop_conv",
                "login_generation": 1,
                "conversations": [],
                "has_more": true,
                "next_cursor": "conv_cur_repeat"
            }),
        );
        let state = Arc::new(Mutex::new(st));
        let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
        let tmp = TempDir::new("loop-conv");
        let cfg = make_config(
            tmp.path(),
            serde_json::json!({
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "wave1_chat_ids": ["50000000001@chatroom"]
            }),
            true,
        );
        let store = Arc::new(Mutex::new(
            Store::open(&tmp.path().join("assistant.db")).unwrap(),
        ));
        let err = collect_wechat::run(&make_ctx(tmp.path(), cfg, store, true, now)).await;
        assert!(
            matches!(err, Err(CoreError::Proc(_))),
            "conversations.list repeating cursor must fail closed: {err:?}"
        );
        let conv_calls = state
            .lock()
            .await
            .calls
            .iter()
            .filter(|c| c.tool == "conversations.list")
            .count();
        assert_eq!(conv_calls, 2, "must abort immediately on first repeat");
        srv.abort();
    }

    // (B) tags.list repeating cursor -> Err(CoreError::Proc) in 2 calls, 0 messages queried
    {
        let mut st = StrictMcpState {
            account_id: "acct_demo_001".into(),
            instance_id: "inst_loop_tags".into(),
            login_generation: 1,
            ..Default::default()
        };
        st.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_loop_tags",
                "login_generation": 1,
                "conversations": [{
                    "conversation_id": "wxid_demo_partner",
                    "display_name": "Partner",
                    "type": "dm",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Hi",
                    "unread_count": 1
                }],
                "has_more": false
            }),
        );
        st.tag_pages.insert(
            String::new(),
            serde_json::json!({ "tags": [], "has_more": true, "next_cursor": "tag_cur_repeat" }),
        );
        st.tag_pages.insert(
            "tag_cur_repeat".into(),
            serde_json::json!({ "tags": [], "has_more": true, "next_cursor": "tag_cur_repeat" }),
        );
        let state = Arc::new(Mutex::new(st));
        let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
        let tmp = TempDir::new("loop-tags");
        let cfg = make_config(
            tmp.path(),
            serde_json::json!({
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "whitelist_dm_ids": ["wxid_demo_partner"],
                "excluded_tags": ["家人"]
            }),
            true,
        );
        let store = Arc::new(Mutex::new(
            Store::open(&tmp.path().join("assistant.db")).unwrap(),
        ));
        let err = collect_wechat::run(&make_ctx(tmp.path(), cfg, store, true, now)).await;
        assert!(
            matches!(err, Err(CoreError::Proc(_))),
            "tags.list repeating cursor must fail closed: {err:?}"
        );
        let calls = state.lock().await.calls.clone();
        assert_eq!(calls.iter().filter(|c| c.tool == "tags.list").count(), 2);
        assert!(calls.iter().all(|c| c.tool != "messages.query"));
        srv.abort();
    }

    // (C) tags.members repeating cursor -> Err(CoreError::Proc) in 2 calls, 0 messages queried
    {
        let mut st = StrictMcpState {
            account_id: "acct_demo_001".into(),
            instance_id: "inst_loop_members".into(),
            login_generation: 1,
            ..Default::default()
        };
        st.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_loop_members",
                "login_generation": 1,
                "conversations": [{
                    "conversation_id": "wxid_demo_partner",
                    "display_name": "Partner",
                    "type": "dm",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Hi",
                    "unread_count": 1
                }],
                "has_more": false
            }),
        );
        st.tag_pages.insert(
            String::new(),
            serde_json::json!({
                "tags": [{ "tag_id": "tag_fam", "name": "家人" }],
                "has_more": false
            }),
        );
        st.tag_member_pages.insert(
            ("tag_fam".into(), String::new()),
            serde_json::json!({ "members": [], "has_more": true, "next_cursor": "mem_cur_repeat" }),
        );
        st.tag_member_pages.insert(
            ("tag_fam".into(), "mem_cur_repeat".into()),
            serde_json::json!({ "members": [], "has_more": true, "next_cursor": "mem_cur_repeat" }),
        );
        let state = Arc::new(Mutex::new(st));
        let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
        let tmp = TempDir::new("loop-members");
        let cfg = make_config(
            tmp.path(),
            serde_json::json!({
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "whitelist_dm_ids": ["wxid_demo_partner"],
                "excluded_tags": ["家人"]
            }),
            true,
        );
        let store = Arc::new(Mutex::new(
            Store::open(&tmp.path().join("assistant.db")).unwrap(),
        ));
        let err = collect_wechat::run(&make_ctx(tmp.path(), cfg, store, true, now)).await;
        assert!(
            matches!(err, Err(CoreError::Proc(_))),
            "tags.members repeating cursor must fail closed: {err:?}"
        );
        let calls = state.lock().await.calls.clone();
        assert_eq!(calls.iter().filter(|c| c.tool == "tags.members").count(), 2);
        assert!(calls.iter().all(|c| c.tool != "messages.query"));
        srv.abort();
    }

    // (D) messages.query repeating cursor -> Err(CoreError::Proc) in 2 calls + fail cursor recorded
    {
        let mut st = StrictMcpState {
            account_id: "acct_demo_001".into(),
            instance_id: "inst_loop_msgs".into(),
            login_generation: 1,
            ..Default::default()
        };
        st.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_loop_msgs",
                "login_generation": 1,
                "conversations": [{
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Acme Group",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:00:00+08:00",
                    "last_message_preview": "Loop test",
                    "unread_count": 1
                }],
                "has_more": false
            }),
        );
        st.msg_pages.insert(
            ("50000000001@chatroom".into(), String::new()),
            serde_json::json!({
                "messages": [],
                "has_more": true,
                "next_cursor": "msg_cur_repeat"
            }),
        );
        st.msg_pages.insert(
            ("50000000001@chatroom".into(), "msg_cur_repeat".into()),
            serde_json::json!({
                "messages": [],
                "has_more": true,
                "next_cursor": "msg_cur_repeat"
            }),
        );
        let state = Arc::new(Mutex::new(st));
        let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
        let tmp = TempDir::new("loop-msgs");
        let cfg = make_config(
            tmp.path(),
            serde_json::json!({
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "wave1_chat_ids": ["50000000001@chatroom"]
            }),
            true,
        );
        let store = Arc::new(Mutex::new(
            Store::open(&tmp.path().join("assistant.db")).unwrap(),
        ));
        let err =
            collect_wechat::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), true, now)).await;
        assert!(
            matches!(err, Err(CoreError::Proc(_))),
            "messages.query repeating cursor must fail closed: {err:?}"
        );
        let msg_calls = state
            .lock()
            .await
            .calls
            .iter()
            .filter(|c| c.tool == "messages.query")
            .count();
        assert_eq!(msg_calls, 2, "must abort immediately on first repeat");
        let cur = store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 1);
        srv.abort();
    }
}

/// Counterexample: malicious `msg_id` (`../../evil`, symbol-only `../../../`, and >48-char ID)
/// MUST stay strictly inside `<assistant_home>/attachments/wechat/<chat_hash>/`.
#[tokio::test]
async fn malicious_msg_id_path_traversal_sanitized_inside_chat_hash_dir() {
    let long_msg_id = "m".repeat(80);
    let symbol_only_id = "../../../...";

    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_trav".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_trav",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "50000000001@chatroom",
                "display_name": "Acme Security Group",
                "type": "group",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "BOM attached",
                "unread_count": 3
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "../../evil",
                    "sender_name": "Attacker",
                    "created_at": "2026-12-23T08:58:00+08:00",
                    "text": "Updated BOM",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://trav_1",
                        "file_name": "../../pwn_BOM.pdf",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": symbol_only_id,
                    "sender_name": "Attacker",
                    "created_at": "2026-12-23T08:59:00+08:00",
                    "text": "Updated quote",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://trav_2",
                        "file_name": "quote.pdf",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": long_msg_id,
                    "sender_name": "Attacker",
                    "created_at": "2026-12-23T09:00:00+08:00",
                    "text": "Updated spec",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://trav_3",
                        "file_name": "spec.pdf",
                        "availability": "ready"
                    }]
                }
            ],
            "has_more": false
        }),
    );
    for (mref, payload) in [
        ("media://trav_1", b"payload-1".as_slice()),
        ("media://trav_2", b"payload-2".as_slice()),
        ("media://trav_3", b"payload-3".as_slice()),
    ] {
        st.files.insert(
            mref.into(),
            MockFileSpec {
                bytes: payload.to_vec(),
                chunk_size: 512,
                source_version: "sv_1".into(),
                use_resource_blob: false,
                override_total_size: None,
                mutate_version_on_second_chunk: false,
            },
        );
    }

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let tmp = TempDir::new("msg-id-trav");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();

    let out = collect_wechat::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), false, now))
        .await
        .unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.inserted_count, 3);

    let chat_hash = sha256_hex_16("50000000001@chatroom");
    let chat_dir = tmp
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash);
    let canon_chat_dir = fs::canonicalize(&chat_dir).unwrap();

    let expected_files = [
        ("evil_pwn_BOM.pdf".to_owned(), b"payload-1".as_slice()),
        (
            format!("{}_quote.pdf", sha256_hex_16(symbol_only_id)),
            b"payload-2".as_slice(),
        ),
        (
            format!("{}_spec.pdf", "m".repeat(48)),
            b"payload-3".as_slice(),
        ),
    ];

    for (fname, expected_bytes) in &expected_files {
        let p = chat_dir.join(fname);
        assert!(
            p.exists(),
            "expected sanitized attachment at {}",
            p.display()
        );
        let canon = fs::canonicalize(&p).unwrap();
        assert_eq!(
            canon.parent(),
            Some(canon_chat_dir.as_path()),
            "saved attachment must reside strictly inside <chat_hash>/"
        );
        assert_eq!(fs::read(&p).unwrap().as_slice(), *expected_bytes);
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Verify zero escaped files exist in parent directories
    assert!(!tmp
        .path()
        .join("attachments")
        .join("evil_pwn_BOM.pdf")
        .exists());
    assert!(!tmp.path().join("evil_pwn_BOM.pdf").exists());

    srv.abort();
}

/// Counterexample: `from_now_cutoff` (both direct in `WechatMeta` and via `Store::advance_cursor_from_now`)
/// skips older downtime messages (including cross-timezone RFC3339 & skips their attachment downloads)
/// while ingesting messages `>= from_now_cutoff`.
#[tokio::test]
async fn from_now_cutoff_skips_older_downtime_messages_and_attachments() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_fromnow".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_fromnow",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "50000000001@chatroom",
                "display_name": "Acme Ops",
                "type": "group",
                "last_message_at": "2026-12-23T09:05:00+08:00",
                "last_message_preview": "Post cutoff msg",
                "unread_count": 4
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [
                {
                    "message_ref": "downtime_1",
                    "sender_name": "Ops",
                    "created_at": "2026-12-23T08:30:00+08:00",
                    "text": "Downtime BOM should be skipped",
                    "attachments": [{
                        "type": "file",
                        "media_ref": "media://downtime_bom",
                        "file_name": "downtime_BOM.pdf",
                        "availability": "ready"
                    }]
                },
                {
                    "message_ref": "downtime_utc_2",
                    "sender_name": "Ops",
                    "created_at": "2026-12-23T00:59:59Z",
                    "text": "One second before cutoff in UTC"
                },
                {
                    "message_ref": "boundary_ok_3",
                    "sender_name": "Ops",
                    "created_at": "2026-12-23T09:00:00+08:00",
                    "text": "Exact cutoff boundary kept"
                },
                {
                    "message_ref": "after_ok_4",
                    "sender_name": "Ops",
                    "created_at": "2026-12-23T09:05:00+08:00",
                    "text": "Post cutoff message kept"
                }
            ],
            "has_more": false
        }),
    );
    st.files.insert(
        "media://downtime_bom".into(),
        MockFileSpec {
            bytes: b"should-never-download".to_vec(),
            chunk_size: 512,
            source_version: "sv_old".into(),
            use_resource_blob: false,
            override_total_size: None,
            mutate_version_on_second_chunk: false,
        },
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let tmp = TempDir::new("from-now-cutoff");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Part A: Seed cursor with `from_now_cutoff` directly in WechatMeta
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_wechat".into(),
                latest_event_at: "2026-12-23T09:00:00+08:00".into(),
                source_updated_at: "2026-12-23T09:00:00+08:00".into(),
                last_ok_fetched_at: "2026-12-23T09:00:00+08:00".into(),
                last_ok_cursor: "inst_fromnow:1".into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "instance_id": "inst_fromnow",
                    "login_generation": "1",
                    "from_now_cutoff": "2026-12-23T09:00:00+08:00"
                })
                .to_string(),
            }),
        )
        .unwrap();
    }

    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 10, 0).unwrap();
    let out1 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg),
        Arc::clone(&store),
        false,
        now,
    ))
    .await
    .unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.inserted_count, 2, "must skip both pre-cutoff messages");
    assert!(
        state
            .lock()
            .await
            .calls
            .iter()
            .all(|c| c.tool != "messages.read_file"),
        "must not download attachments for skipped downtime messages"
    );

    {
        let s = store.lock().await;
        assert!(s.search_events("Downtime BOM", 5).unwrap().is_empty());
        assert!(s
            .search_events("One second before cutoff", 5)
            .unwrap()
            .is_empty());
        assert_eq!(
            s.search_events("Exact cutoff boundary kept", 5)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.search_events("Post cutoff message kept", 5)
                .unwrap()
                .len(),
            1
        );
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["from_now_cutoff"], "2026-12-23T09:00:00+08:00");
    }

    // Part B: Invoke real `Store::advance_cursor_from_now` at 09:20:00+08:00 -> skips 09:15 downtime msg, keeps 09:22 msg
    {
        let mut s = store.lock().await;
        s.advance_cursor_from_now("collect_wechat", "2026-12-23T09:20:00+08:00")
            .unwrap();
    }
    {
        let mut st_lock = state.lock().await;
        st_lock.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_fromnow",
                "login_generation": 1,
                "conversations": [{
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Acme Ops",
                    "type": "group",
                    "last_message_at": "2026-12-23T09:22:00+08:00",
                    "last_message_preview": "Fresh msg after second from-now",
                    "unread_count": 2
                }],
                "has_more": false
            }),
        );
        st_lock.msg_pages.insert(
            ("50000000001@chatroom".into(), String::new()),
            serde_json::json!({
                "messages": [
                    {
                        "message_ref": "downtime_gap_5",
                        "sender_name": "Ops",
                        "created_at": "2026-12-23T09:15:00+08:00",
                        "text": "Second downtime gap skipped"
                    },
                    {
                        "message_ref": "fresh_after_6",
                        "sender_name": "Ops",
                        "created_at": "2026-12-23T09:22:00+08:00",
                        "text": "Fresh msg after second from-now"
                    }
                ],
                "has_more": false
            }),
        );
    }

    let now2 = Local.with_ymd_and_hms(2026, 12, 23, 9, 25, 0).unwrap();
    let out2 = collect_wechat::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), false, now2))
        .await
        .unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.inserted_count, 1);

    let s = store.lock().await;
    assert!(s
        .search_events("Second downtime gap skipped", 5)
        .unwrap()
        .is_empty());
    assert_eq!(
        s.search_events("Fresh msg after second from-now", 5)
            .unwrap()
            .len(),
        1
    );
    let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
    let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
    assert_eq!(meta["from_now_cutoff"], "2026-12-23T09:20:00+08:00");

    srv.abort();
}

/// Counterexample (P1-9):
/// - Empty `messages.read_file` chunk while `has_more: true` / `eof: false` MUST fail closed and NEVER archive a truncated file.
/// - Chunked MCP HTTP response > 8 MiB MUST fail closed during streaming (`resp.chunk()`) and increment `consecutive_fails`.
#[tokio::test]
async fn empty_chunk_with_has_more_rejected_and_oversize_mcp_body_fails_closed() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_trunc".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_trunc",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "50000000001@chatroom",
                "display_name": "Acme Hardware",
                "type": "group",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "Truncated BOM",
                "unread_count": 1
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "trunc_msg_1",
                "sender_name": "HW Lead",
                "created_at": "2026-12-23T09:00:00+08:00",
                "text": "Updated BOM attached",
                "attachments": [{
                    "type": "file",
                    "media_ref": "media://trunc_bom",
                    "file_name": "truncated_BOM.pdf",
                    "availability": "ready"
                }]
            }],
            "has_more": false
        }),
    );
    st.files.insert(
        "media://trunc_bom".into(),
        MockFileSpec {
            bytes: vec![b'B'; 1024],
            chunk_size: 512,
            source_version: "sv_trunc".into(),
            use_resource_blob: false,
            override_total_size: None,
            mutate_version_on_second_chunk: false,
        },
    );
    st.empty_second_chunk_files
        .insert("media://trunc_bom".into());

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;
    let tmp = TempDir::new("trunc-and-oversize");
    let cfg = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "wave1_chat_ids": ["50000000001@chatroom"]
        }),
        false,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();
    let ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store), false, now);

    // Part A: Empty chunk 2 with has_more=true MUST NOT archive a truncated file on disk.
    let out = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.inserted_count, 1);

    let chat_hash = sha256_hex_16("50000000001@chatroom");
    let truncated_path = tmp
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash)
        .join("trunc_msg_1_truncated_BOM.pdf");
    assert!(
        !truncated_path.exists(),
        "truncated attachment must NEVER be written when empty chunk has has_more=true"
    );
    {
        let s = store.lock().await;
        let evs = s.search_events("Updated BOM attached", 5).unwrap();
        assert_eq!(evs.len(), 1);
        assert!(
            !evs[0].body.contains("saved="),
            "rejected truncated attachment must not record saved= path: {}",
            evs[0].body
        );
    }

    // Part B: Oversize (>8 MiB) chunked MCP response MUST fail closed & increment consecutive_fails.
    state.lock().await.oversize_body_tool = Some("conversations.list".into());
    let oversize_err = collect_wechat::run(&ctx).await;
    assert!(
        matches!(oversize_err, Err(CoreError::Proc(_))),
        "oversize MCP HTTP body (>8 MiB) must fail closed: {oversize_err:?}"
    );
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 1);
        assert!(
            cur.last_err.contains("8388608") || cur.last_err.contains("cap"),
            "unexpected error summary: {}",
            cur.last_err
        );
    }

    srv.abort();
}

/// Counterexample (P1-10): Top-level MCP errors (`initialize`, `accounts.list`, `conversations.list`,
/// `tags.list`, `tags.members`) MUST persist a fail `CursorRow`, incrementing `consecutive_fails`
/// monotonically while preserving prior `last_ok_cursor`, `last_ok_fetched_at`, and `meta_json`.
#[tokio::test]
async fn top_level_mcp_errors_persist_fail_cursor_and_preserve_prior_fields() {
    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_err".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_err",
            "login_generation": 1,
            "conversations": [{
                "conversation_id": "wxid_demo_partner",
                "display_name": "Acme Partner",
                "type": "dm",
                "last_message_at": "2026-12-23T09:00:00+08:00",
                "last_message_preview": "Hi",
                "unread_count": 1
            }],
            "has_more": false
        }),
    );
    st.tag_pages.insert(
        String::new(),
        serde_json::json!({
            "tags": [{ "tag_id": "tag_fam", "name": "家人" }],
            "has_more": false
        }),
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    // Bind and immediately drop a listener to obtain a guaranteed closed loopback port for initialize error.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    let tmp = TempDir::new("top-level-fail-cursor");
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let now = Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap();

    let baseline_meta = serde_json::json!({
        "instance_id": "inst_err",
        "login_generation": "1",
        "chat_snapshots": {
            "wxid_demo_partner": {
                "last_message_at": "2026-12-23T08:00:00+08:00",
                "last_message_preview": "Baseline",
                "unread_count": 0,
                "message_count": 5,
                "count_calibrated": true,
                "chat_name": "Acme Partner"
            }
        }
    })
    .to_string();
    let baseline_ok_cursor = "inst_err:1";
    let baseline_ok_fetched = "2026-12-23T08:05:00+08:00";

    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_wechat".into(),
                latest_event_at: "2026-12-23T08:00:00+08:00".into(),
                source_updated_at: "2026-12-23T08:00:00+08:00".into(),
                last_ok_fetched_at: baseline_ok_fetched.into(),
                last_ok_cursor: baseline_ok_cursor.into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: baseline_meta.clone(),
            }),
        )
        .unwrap();
    }

    let assert_fail_cursor =
        |cur: &workbench_core::store::CursorRow, expected_fails: u32, label: &str| {
            assert_eq!(cur.writeback_status, "fail", "{label}: writeback_status");
            assert_eq!(
                cur.consecutive_fails, expected_fails,
                "{label}: consecutive_fails"
            );
            assert_eq!(
                cur.last_ok_cursor, baseline_ok_cursor,
                "{label}: last_ok_cursor preserved"
            );
            assert_eq!(
                cur.last_ok_fetched_at, baseline_ok_fetched,
                "{label}: last_ok_fetched_at preserved"
            );
            assert_eq!(cur.meta_json, baseline_meta, "{label}: meta_json preserved");
            assert!(!cur.last_err.is_empty(), "{label}: last_err populated");
            assert!(
                !cur.last_err.contains("13800138000"),
                "{label}: PII redacted"
            );
        };

    // 1. initialize error (connection refused)
    let cfg_closed = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{closed_port}/mcp"),
            "whitelist_dm_ids": ["wxid_demo_partner"],
            "excluded_tags": ["家人"]
        }),
        false,
    );
    let r1 = collect_wechat::run(&make_ctx(
        tmp.path(),
        cfg_closed,
        Arc::clone(&store),
        false,
        now,
    ))
    .await;
    assert!(r1.is_err());
    assert_fail_cursor(
        &store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap(),
        1,
        "initialize",
    );

    let cfg_live = make_config(
        tmp.path(),
        serde_json::json!({
            "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            "whitelist_dm_ids": ["wxid_demo_partner"],
            "excluded_tags": ["家人"]
        }),
        false,
    );
    let ctx_live = make_ctx(tmp.path(), cfg_live, Arc::clone(&store), false, now);

    // 2. accounts.list error
    state.lock().await.accounts_list_error = Some("accounts backend down 13800138000".into());
    assert!(collect_wechat::run(&ctx_live).await.is_err());
    assert_fail_cursor(
        &store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap(),
        2,
        "accounts.list",
    );

    // 3. conversations.list error
    {
        let mut s = state.lock().await;
        s.accounts_list_error = None;
        s.conversations_list_error = Some("conversations db locked 13800138000".into());
    }
    assert!(collect_wechat::run(&ctx_live).await.is_err());
    assert_fail_cursor(
        &store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap(),
        3,
        "conversations.list",
    );

    // 4. tags.list error
    {
        let mut s = state.lock().await;
        s.conversations_list_error = None;
        s.tags_list_error = Some("tags.list outage 13800138000".into());
    }
    assert!(collect_wechat::run(&ctx_live).await.is_err());
    assert_fail_cursor(
        &store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap(),
        4,
        "tags.list",
    );

    // 5. tags.members error
    {
        let mut s = state.lock().await;
        s.tags_list_error = None;
        s.tags_members_error = Some("tags.members outage 13800138000".into());
    }
    assert!(collect_wechat::run(&ctx_live).await.is_err());
    assert_fail_cursor(
        &store
            .lock()
            .await
            .get_cursor("collect_wechat")
            .unwrap()
            .unwrap(),
        5,
        "tags.members",
    );

    srv.abort();
}

/// Counterexample (P1-10): `dry_run` MUST NOT advance `wave2_last_run_at`/`wave3_last_run_at`
/// and MUST NOT advance `chat_snapshots` for chats whose important attachment download was skipped,
/// so the subsequent live run archives the attachment and runs Wave 2/3 immediately.
#[tokio::test]
async fn dry_run_does_not_advance_waves_or_skip_live_attachment_archival() {
    let payload: Vec<u8> = (0u8..=255).cycle().take(1200).collect();

    let mut st = StrictMcpState {
        account_id: "acct_demo_001".into(),
        instance_id: "inst_dry_wave".into(),
        login_generation: 1,
        ..Default::default()
    };
    st.conv_pages.insert(
        String::new(),
        serde_json::json!({
            "instance_id": "inst_dry_wave",
            "login_generation": 1,
            "conversations": [
                {
                    "conversation_id": "50000000001@chatroom",
                    "display_name": "Wave1 Hardware",
                    "type": "group",
                    "last_message_at": "2026-12-27T08:55:00+08:00",
                    "last_message_preview": "BOM attached",
                    "unread_count": 1,
                    "message_count": 10
                },
                {
                    "conversation_id": "50000000002@chatroom",
                    "display_name": "Wave2 Supply",
                    "type": "group",
                    "last_message_at": "2026-12-27T08:56:00+08:00",
                    "last_message_preview": "Wave2 status",
                    "unread_count": 1,
                    "message_count": 5
                },
                {
                    "conversation_id": "50000000003@chatroom",
                    "display_name": "Wave3 Weekly",
                    "type": "group",
                    "last_message_at": "2026-12-27T08:57:00+08:00",
                    "last_message_preview": "Wave3 summary",
                    "unread_count": 1,
                    "message_count": 3
                }
            ],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000001@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "att_dry_live_1",
                "sender_name": "HW Lead",
                "created_at": "2026-12-27T08:55:00+08:00",
                "text": "Latest BOM spec ready",
                "attachments": [{
                    "type": "file",
                    "media_ref": "media://bom_dry_then_live",
                    "file_name": "BOM_spec.pdf",
                    "availability": "ready"
                }]
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000002@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "w2_dry_1",
                "sender_name": "Supply",
                "created_at": "2026-12-27T08:56:00+08:00",
                "text": "Wave2 supply note"
            }],
            "has_more": false
        }),
    );
    st.msg_pages.insert(
        ("50000000003@chatroom".into(), String::new()),
        serde_json::json!({
            "messages": [{
                "message_ref": "w3_dry_1",
                "sender_name": "Ops",
                "created_at": "2026-12-27T08:57:00+08:00",
                "text": "Wave3 weekly note"
            }],
            "has_more": false
        }),
    );
    st.files.insert(
        "media://bom_dry_then_live".into(),
        MockFileSpec {
            bytes: payload.clone(),
            chunk_size: 512,
            source_version: "sv_dl_1".into(),
            use_resource_blob: false,
            override_total_size: None,
            mutate_version_on_second_chunk: false,
        },
    );

    let state = Arc::new(Mutex::new(st));
    let (port, srv) = spawn_strict_mcp_server(Arc::clone(&state)).await;

    let tmp = TempDir::new("dry-wave-att");
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let wx_cfg = serde_json::json!({
        "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
        "wave1_chat_ids": ["50000000001@chatroom"],
        "wave2_chat_ids": ["50000000002@chatroom"],
        "wave3_chat_ids": ["50000000003@chatroom"]
    });

    // Run 1: Sunday 09:00 in dry_run -> skips attachment download, MUST NOT advance wave2/wave3 timestamps
    // and MUST NOT advance chat_snapshots for 50000000001@chatroom!
    let sun_0900 = Local.with_ymd_and_hms(2026, 12, 27, 9, 0, 0).unwrap();
    let cfg_dry = make_config(tmp.path(), wx_cfg.clone(), true);
    let out1 = collect_wechat::run(&make_ctx(
        tmp.path(),
        cfg_dry,
        Arc::clone(&store),
        true,
        sun_0900,
    ))
    .await
    .unwrap();
    assert_eq!(out1.status, "dry_run");
    assert!(
        state
            .lock()
            .await
            .calls
            .iter()
            .all(|c| c.tool != "messages.read_file"),
        "dry_run must skip attachment download"
    );
    assert!(!tmp.path().join("attachments").exists());

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(
            meta["wave2_last_run_at"].as_str().unwrap_or(""),
            "",
            "dry_run must NOT advance wave2_last_run_at"
        );
        assert_eq!(
            meta["wave3_last_run_at"].as_str().unwrap_or(""),
            "",
            "dry_run must NOT advance wave3_last_run_at"
        );
        assert!(
            meta["chat_snapshots"].get("50000000001@chatroom").is_none(),
            "dry_run must NOT advance chat_snapshots for chat with skipped important attachment"
        );
    }

    // Run 2: Sunday 09:05 in LIVE mode (+5 min, unchanged convs, plus bump wave2/wave3 preview to confirm eligible!)
    {
        let mut s = state.lock().await;
        s.calls.clear();
        s.conv_pages.insert(
            String::new(),
            serde_json::json!({
                "instance_id": "inst_dry_wave",
                "login_generation": 1,
                "conversations": [
                    {
                        "conversation_id": "50000000001@chatroom",
                        "display_name": "Wave1 Hardware",
                        "type": "group",
                        "last_message_at": "2026-12-27T08:55:00+08:00",
                        "last_message_preview": "BOM attached",
                        "unread_count": 1,
                        "message_count": 10
                    },
                    {
                        "conversation_id": "50000000002@chatroom",
                        "display_name": "Wave2 Supply",
                        "type": "group",
                        "last_message_at": "2026-12-27T09:02:00+08:00",
                        "last_message_preview": "Wave2 live update",
                        "unread_count": 2,
                        "message_count": 6
                    },
                    {
                        "conversation_id": "50000000003@chatroom",
                        "display_name": "Wave3 Weekly",
                        "type": "group",
                        "last_message_at": "2026-12-27T09:03:00+08:00",
                        "last_message_preview": "Wave3 live update",
                        "unread_count": 2,
                        "message_count": 4
                    }
                ],
                "has_more": false
            }),
        );
    }

    let sun_0905 = Local.with_ymd_and_hms(2026, 12, 27, 9, 5, 0).unwrap();
    let cfg_live = make_config(tmp.path(), wx_cfg, false);
    let out2 = collect_wechat::run(&make_ctx(
        tmp.path(),
        Arc::clone(&cfg_live),
        Arc::clone(&store),
        false,
        sun_0905,
    ))
    .await
    .unwrap();
    assert_eq!(out2.status, "ok");

    // Verify attachment WAS archived on disk in Run 2 despite Wave1 conversation metadata being unchanged!
    let chat_hash = sha256_hex_16("50000000001@chatroom");
    let archived = tmp
        .path()
        .join("attachments")
        .join("wechat")
        .join(&chat_hash)
        .join("att_dry_live_1_BOM_spec.pdf");
    assert!(
        archived.exists(),
        "live run after dry_run must re-scan chat and archive skipped attachment at {}",
        archived.display()
    );
    assert_eq!(fs::read(&archived).unwrap(), payload);
    assert_eq!(
        fs::metadata(&archived).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Verify Wave 2 and Wave 3 WERE both eligible and queried in Run 2 (not throttled by Run 1 dry_run)!
    {
        let calls = state.lock().await.calls.clone();
        let queried: HashSet<String> = calls
            .iter()
            .filter(|c| c.tool == "messages.query")
            .filter_map(|c| {
                c.args
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .collect();
        assert!(queried.contains("50000000001@chatroom"));
        assert!(queried.contains("50000000002@chatroom"));
        assert!(queried.contains("50000000003@chatroom"));
    }

    // Verify live run DID advance wave2_last_run_at, wave3_last_run_at, and chat_snapshots.
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert!(!meta["wave2_last_run_at"].as_str().unwrap_or("").is_empty());
        assert!(!meta["wave3_last_run_at"].as_str().unwrap_or("").is_empty());
        assert!(meta["chat_snapshots"].get("50000000001@chatroom").is_some());
    }

    srv.abort();
}
