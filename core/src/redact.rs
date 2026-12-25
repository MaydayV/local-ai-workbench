use std::sync::OnceLock;

use chrono::NaiveDate;
use regex::Regex;
use serde::{Deserialize, Serialize};

const USCC_WEIGHTS: [u32; 17] = [
    1, 3, 9, 27, 19, 26, 16, 17, 20, 29, 25, 13, 8, 24, 10, 30, 28,
];
const USCC_CHARSET: &[u8; 31] = b"0123456789ABCDEFGHJKLMNPQRTUWXY";

const ID_CARD_WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
const ID_CARD_CHECK_MAP: &[u8; 11] = b"10X98765432";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactCounts {
    pub phone: usize,
    pub tax_id: usize,
    pub bank_acct: usize,
    pub otp: usize,
    pub id_card: usize,
    pub address: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactResult {
    pub text: String,
    pub counts: RedactCounts,
    pub total_replacements: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PiiKind {
    Secret = 0,
    BankAcct = 1,
    TaxId = 2,
    Otp = 3,
    Address = 4,
    IdCard = 5,
    Phone = 6,
}

#[derive(Debug, Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
    priority: u8,
    kind: PiiKind,
}

struct RedactEngine {
    phone_cn: Regex,
    phone_letter_prefixed: Regex,
    phone_intl: Regex,
    iso_date: Regex,
    phone_landline: Regex,
    phone_order_prefix: Regex,
    tax_id_ctx: Regex,
    tax_id_standalone: Regex,
    bank_acct: Regex,
    bank_acct_unionpay: Regex,
    otp: Regex,
    otp_pre: Regex,
    id_card: Regex,
    addr_ctx: Regex,
    addr_tech_prefix: Regex,
    addr_street: Regex,
    secret_bearer: Regex,
    secret_basic: Regex,
    secret_tokens: Regex,
    secret_kv: Regex,
    secret_url_userinfo: Regex,
    secret_url_query: Regex,
}

static ENGINE: OnceLock<RedactEngine> = OnceLock::new();

fn compile_regex(pattern: &str) -> Regex {
    // All patterns are static literals validated by unit tests.
    #[allow(clippy::expect_used)]
    Regex::new(pattern).expect("static redact regex must compile")
}

fn engine() -> &'static RedactEngine {
    ENGINE.get_or_init(|| RedactEngine {
        phone_cn: compile_regex(
            r"(?:(?:\+|00)86[-\s]?)?1[3-9]\d(?:\d{8}|[-\s]\d{4}[-\s]\d{4}|[-\s]\d{3}[-\s]\d{5}|[-\s]\d{5}[-\s]\d{3}|\d[-\s]\d{3}[-\s]\d{4}|\d[-\s]\d{4}[-\s]\d{3}|\d{2}[-\s]\d{6}|\d{4}[-\s]\d{4}|[-\s]\d{8})",
        ),
        phone_letter_prefixed: compile_regex(
            r"(?i)(?:wechat|mobile|phone|call|cell|tel|mob|vx|wx|qq|ph|v)[:：\s_-]?((?:(?:\+|00)86[-\s]?)?1[3-9]\d(?:\d{8}|[-\s]\d{4}[-\s]\d{4}|[-\s]\d{3}[-\s]\d{5}|[-\s]\d{5}[-\s]\d{3}|\d[-\s]\d{3}[-\s]\d{4}|\d[-\s]\d{4}[-\s]\d{3}|\d{2}[-\s]\d{6}|\d{4}[-\s]\d{4}|[-\s]\d{8}))",
        ),
        phone_intl: compile_regex(
            r"\+[1-9]\d{0,2}(?:[- ]?\(\d{1,5}\)[- ]?\d{1,8}(?:[- ]\d{1,8}){0,4}|(?:[- ]\d{1,8}){2,5}|[- ]\d{7,12}|\d{8,14})",
        ),
        iso_date: compile_regex(
            r"\b(?:19|20)\d{2}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])\b",
        ),
        phone_landline: compile_regex(r"0[1-9]\d{1,2}-\d{7,8}(?:-\d{1,5})?"),
        phone_order_prefix: compile_regex(
            r"(?i)(?:订单号?|单号|运单号?|PO|Order|SN|Tracking)[:：\s#-]*$",
        ),
        tax_id_ctx: compile_regex(
            r"(?i)(?:税号|纳税人识别号|统一社会信用代码|USCC|TIN|\btax(?:\s*(?:id|no\.?|code))?)[:：\s]*([0-9A-Za-z]{15,20})",
        ),
        tax_id_standalone: compile_regex(
            r"(?i)[0-9A-HJ-NPQRTUWXY]{2}\d{6}[0-9A-HJ-NPQRTUWXY]{10}",
        ),
        bank_acct: compile_regex(
            r"(?i)(?:银行账号|公户|对公账户|开户行账号|银行卡号|收款账号|打款账号|账号|卡号|account\s*no\.?)(?:[（(][^）)]{0,16}[）)])?[:：\s]*((?:\d[-\s]?){12,25}\d)",
        ),
        bank_acct_unionpay: compile_regex(r"62\d{14,17}"),
        otp: compile_regex(
            r"(?i)(?:验证码|动态码|授权码|OTP|verification\s*code|auth\s*code|login\s*code|passcode|2FA(?:\s*code)?)[^\d\n]{0,16}(\d{4,8})",
        ),
        otp_pre: compile_regex(
            r"(\d{4,8})[^\d\n]{0,12}(?:是您的|为您的|为)?(?:登录|动态|安全|短信)?(?:验证码|动态码|授权码)",
        ),
        id_card: compile_regex(
            r"[1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[0-9Xx]",
        ),
        addr_ctx: compile_regex(
            r"(?i)(家庭住址|收货地址|公司地址|详细地址|门牌号|联系地址|办公地址|收件地址|地址|\bAddress)[:：\s]*([^\n]{6,240})",
        ),
        addr_tech_prefix: compile_regex(
            r"(?i)(?:接口|请求|回调|网站|网页|网|服务器|服务|访问|下载|上传|跳转|链接|仓库|文档|项目|页面|入口|监听|绑定|代理|网关|目标|源|内存|邮箱|邮件|域名|端点|后端|前端|测试|线上|内网|公网|远程|本地|网络|主机|节点|集群|镜像|固件|路由|管理|后台|控制台|面板|登录|预览|分享|播放|资源|发布|(?:^|[^A-Za-z0-9_])(?:ip|ipv4|ipv6|mac|url|uri|api|http|https|dns|rpc|mcp|ssh|ftp|tcp|udp|ws|wss|git|cdn|oss|s3|webhook|endpoint|callback|server|email|e-mail|mail|web|site|host|listen|bind|remote|local|source|src|dest|dst|destination|target|memory|mem|network|net|gateway|proxy|socket|peer|client|node|broadcast|multicast|hardware|hw|link|repo|repository|wallet|base|service|backend|frontend|upstream|downstream|redirect|download|upload))[ \t_-]*$",
        ),
        addr_street: compile_regex(
            r"[^\s,，。;；]{2,10}(?:省|市)[^\s,，。;；]{2,12}(?:区|县)[^\s,，。;；]{2,20}(?:路|街|道|巷|村)[^\s,，。;；]{0,12}\d{1,5}(?:号|弄|栋|单元|室)",
        ),
        secret_bearer: compile_regex(r"(?i)\bBearer\s+([A-Za-z0-9._~+/=-]{8,})"),
        secret_basic: compile_regex(r"(?i)\bBasic\s+([A-Za-z0-9+/=]{8,})"),
        secret_tokens: compile_regex(
            r"\b(?:sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{16,}|AKIA[0-9A-Z]{16})\b",
        ),
        secret_kv: compile_regex(
            r#"(?i)\b(?:api[_-]?key|secret|password|access_token)\s*[:=]\s*["']?([^\s"'&,;]{6,})"#,
        ),
        secret_url_userinfo: compile_regex(r"https?://([^\s/@?#]+:[^\s/@?#]+)@"),
        secret_url_query: compile_regex(
            r"(?i)[?&](?:api_key|apikey|token|access_token|secret|key|password)=([^&\s#]+)",
        ),
    })
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn has_alnum_before(s: &str, start: usize) -> bool {
    s[..start]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric())
}

fn has_alnum_after(s: &str, end: usize) -> bool {
    s[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
}

fn has_digit_before(s: &str, start: usize) -> bool {
    s[..start]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_digit())
}

fn has_digit_after(s: &str, end: usize) -> bool {
    s[end..].chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn preceded_by_order_prefix(eng: &RedactEngine, input: &str, start: usize) -> bool {
    let lookback_start = floor_char_boundary(input, start.saturating_sub(16));
    let prefix = &input[lookback_start..start];
    eng.phone_order_prefix.is_match(prefix)
}

fn preceded_by_tech_addr_prefix(eng: &RedactEngine, input: &str, start: usize) -> bool {
    let lookback_start = floor_char_boundary(input, start.saturating_sub(24));
    let prefix = &input[lookback_start..start];
    eng.addr_tech_prefix.is_match(prefix)
}

fn is_valid_luhn(digits: &str) -> bool {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum: u32 = 0;
    let mut double = false;
    for b in digits.bytes().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn uscc_char_value(byte: u8) -> Option<u32> {
    let upper = byte.to_ascii_uppercase();
    USCC_CHARSET
        .iter()
        .position(|&c| c == upper)
        .and_then(|idx| u32::try_from(idx).ok())
}

/// Validate an 18-character Unified Social Credit Code per GB 32100-2015.
fn is_valid_uscc(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.len() != 18 {
        return false;
    }
    let authority = bytes[0].to_ascii_uppercase();
    let category = bytes[1].to_ascii_uppercase();
    let valid_prefix = matches!(
        (authority, category),
        (b'1' | b'5' | b'9', b'1' | b'2' | b'3' | b'9') | (b'Y', b'1')
    );
    if !valid_prefix {
        return false;
    }
    if !bytes[2..8].iter().all(u8::is_ascii_digit) {
        return false;
    }

    let mut sum: u32 = 0;
    for (idx, &weight) in USCC_WEIGHTS.iter().enumerate() {
        let Some(val) = uscc_char_value(bytes[idx]) else {
            return false;
        };
        sum += val * weight;
    }
    let expected_idx = ((31 - (sum % 31)) % 31) as usize;
    USCC_CHARSET
        .get(expected_idx)
        .is_some_and(|&expected| expected == bytes[17].to_ascii_uppercase())
}

/// Validate an 18-character PRC Resident ID Card per GB 11643-1999.
fn is_valid_cn_id_card(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.len() != 18 {
        return false;
    }
    if !bytes[..17].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let Ok(year) = candidate[6..10].parse::<i32>() else {
        return false;
    };
    let Ok(month) = candidate[10..12].parse::<u32>() else {
        return false;
    };
    let Ok(day) = candidate[12..14].parse::<u32>() else {
        return false;
    };
    if NaiveDate::from_ymd_opt(year, month, day).is_none() {
        return false;
    }

    let mut sum: u32 = 0;
    for (idx, &weight) in ID_CARD_WEIGHTS.iter().enumerate() {
        sum += u32::from(bytes[idx] - b'0') * weight;
    }
    let expected_idx = (sum % 11) as usize;
    ID_CARD_CHECK_MAP
        .get(expected_idx)
        .is_some_and(|&expected| expected == bytes[17].to_ascii_uppercase())
}

pub fn redact(input: &str) -> RedactResult {
    if input.is_empty() {
        return RedactResult {
            text: String::new(),
            counts: RedactCounts::default(),
            total_replacements: 0,
        };
    }

    let eng = engine();
    let mut candidates: Vec<Span> = Vec::new();

    // 1. Contextual Bank Account
    for caps in eng.bank_acct.captures_iter(input) {
        if let Some(m) = caps.get(1) {
            if !has_alnum_after(input, m.end()) {
                candidates.push(Span {
                    start: m.start(),
                    end: m.end(),
                    priority: 1,
                    kind: PiiKind::BankAcct,
                });
            }
        }
    }

    // 2. Contextual Tax ID
    for caps in eng.tax_id_ctx.captures_iter(input) {
        if let Some(m) = caps.get(1) {
            if !has_alnum_after(input, m.end()) && m.as_str().bytes().any(|b| b.is_ascii_digit()) {
                candidates.push(Span {
                    start: m.start(),
                    end: m.end(),
                    priority: 1,
                    kind: PiiKind::TaxId,
                });
            }
        }
    }

    // 3. Contextual OTP (post-keyword and pre-keyword)
    for caps in eng.otp.captures_iter(input) {
        if let Some(m) = caps.get(1) {
            if !has_digit_after(input, m.end()) {
                candidates.push(Span {
                    start: m.start(),
                    end: m.end(),
                    priority: 1,
                    kind: PiiKind::Otp,
                });
            }
        }
    }
    for caps in eng.otp_pre.captures_iter(input) {
        if let Some(m) = caps.get(1) {
            if !has_digit_before(input, m.start()) && !has_digit_after(input, m.end()) {
                candidates.push(Span {
                    start: m.start(),
                    end: m.end(),
                    priority: 1,
                    kind: PiiKind::Otp,
                });
            }
        }
    }

    // 0. Credentials, tokens, URL userinfo & sensitive query parameters
    for re in [
        &eng.secret_bearer,
        &eng.secret_basic,
        &eng.secret_kv,
        &eng.secret_url_userinfo,
        &eng.secret_url_query,
    ] {
        for caps in re.captures_iter(input) {
            if let Some(m) = caps.get(1) {
                candidates.push(Span {
                    start: m.start(),
                    end: m.end(),
                    priority: 0,
                    kind: PiiKind::Secret,
                });
            }
        }
    }
    for m in eng.secret_tokens.find_iter(input) {
        candidates.push(Span {
            start: m.start(),
            end: m.end(),
            priority: 0,
            kind: PiiKind::Secret,
        });
    }

    // 4. Contextual Address
    for caps in eng.addr_ctx.captures_iter(input) {
        if let (Some(kw), Some(m)) = (caps.get(1), caps.get(2)) {
            let is_bare_addr = kw.as_str() == "地址" || kw.as_str().eq_ignore_ascii_case("address");
            if is_bare_addr && preceded_by_tech_addr_prefix(eng, input, kw.start()) {
                continue;
            }
            candidates.push(Span {
                start: m.start(),
                end: m.end(),
                priority: 1,
                kind: PiiKind::Address,
            });
        }
    }

    // 5. Street-doorplate Address
    for m in eng.addr_street.find_iter(input) {
        candidates.push(Span {
            start: m.start(),
            end: m.end(),
            priority: 2,
            kind: PiiKind::Address,
        });
    }

    // 6. Resident ID Card (GB 11643-1999 check digit + calendar date validated)
    for m in eng.id_card.find_iter(input) {
        if !has_alnum_before(input, m.start())
            && !has_alnum_after(input, m.end())
            && is_valid_cn_id_card(m.as_str())
        {
            candidates.push(Span {
                start: m.start(),
                end: m.end(),
                priority: 3,
                kind: PiiKind::IdCard,
            });
        }
    }

    // 7. Standalone USCC / Tax ID (GB 32100-2015 check digit + registry prefix validated)
    for m in eng.tax_id_standalone.find_iter(input) {
        if !has_alnum_before(input, m.start())
            && !has_alnum_after(input, m.end())
            && is_valid_uscc(m.as_str())
        {
            candidates.push(Span {
                start: m.start(),
                end: m.end(),
                priority: 4,
                kind: PiiKind::TaxId,
            });
        }
    }

    // 7b. Bare UnionPay card (62\d{14,17} validated with Luhn checksum, excluding order prefixes)
    for m in eng.bank_acct_unionpay.find_iter(input) {
        if has_alnum_before(input, m.start()) || has_alnum_after(input, m.end()) {
            continue;
        }
        if preceded_by_order_prefix(eng, input, m.start()) {
            continue;
        }
        if is_valid_luhn(m.as_str()) {
            candidates.push(Span {
                start: m.start(),
                end: m.end(),
                priority: 4,
                kind: PiiKind::BankAcct,
            });
        }
    }

    // 8. Mobile/Phone (CN mobile, letter-prefixed contact mobiles, international E.164, CN landlines)
    for m in eng.phone_cn.find_iter(input) {
        if has_alnum_before(input, m.start()) || has_alnum_after(input, m.end()) {
            continue;
        }
        if preceded_by_order_prefix(eng, input, m.start()) {
            continue;
        }
        candidates.push(Span {
            start: m.start(),
            end: m.end(),
            priority: 5,
            kind: PiiKind::Phone,
        });
    }

    for caps in eng.phone_letter_prefixed.captures_iter(input) {
        if let (Some(full), Some(m)) = (caps.get(0), caps.get(1)) {
            if has_alnum_before(input, full.start()) || has_alnum_after(input, m.end()) {
                continue;
            }
            if preceded_by_order_prefix(eng, input, full.start()) {
                continue;
            }
            candidates.push(Span {
                start: m.start(),
                end: m.end(),
                priority: 5,
                kind: PiiKind::Phone,
            });
        }
    }

    for m in eng.phone_intl.find_iter(input) {
        if has_alnum_before(input, m.start()) || has_alnum_after(input, m.end()) {
            continue;
        }
        if input[..m.start()].ends_with('+') {
            continue;
        }
        if preceded_by_order_prefix(eng, input, m.start()) {
            continue;
        }
        let matched = m.as_str();
        let has_separator = matched[1..]
            .bytes()
            .any(|b| matches!(b, b'-' | b' ' | b'(' | b')'));
        let digit_count = matched.bytes().filter(u8::is_ascii_digit).count();
        if has_separator {
            if !(9..=15).contains(&digit_count) || eng.iso_date.is_match(matched) {
                continue;
            }
        } else if !(10..=15).contains(&digit_count) {
            continue;
        }
        candidates.push(Span {
            start: m.start(),
            end: m.end(),
            priority: 5,
            kind: PiiKind::Phone,
        });
    }

    for m in eng.phone_landline.find_iter(input) {
        if has_alnum_before(input, m.start()) || has_alnum_after(input, m.end()) {
            continue;
        }
        if preceded_by_order_prefix(eng, input, m.start()) {
            continue;
        }
        candidates.push(Span {
            start: m.start(),
            end: m.end(),
            priority: 5,
            kind: PiiKind::Phone,
        });
    }

    if candidates.is_empty() {
        return RedactResult {
            text: input.to_owned(),
            counts: RedactCounts::default(),
            total_replacements: 0,
        };
    }

    // Sort by (priority, start, longest match first) for conflict resolution,
    // then select non-overlapping spans, then sort selected spans by start offset.
    candidates.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.start.cmp(&b.start))
            .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
    });

    let mut chosen: Vec<Span> = Vec::new();
    for cand in candidates {
        let overlaps = chosen
            .iter()
            .any(|s| cand.start < s.end && s.start < cand.end);
        if !overlaps {
            chosen.push(cand);
        }
    }
    chosen.sort_by_key(|s| s.start);

    let mut out = String::with_capacity(input.len());
    let mut counts = RedactCounts::default();
    let mut secret_count = 0usize;
    let mut cursor = 0usize;

    for span in chosen {
        out.push_str(&input[cursor..span.start]);
        let placeholder = match span.kind {
            PiiKind::Secret => {
                secret_count += 1;
                format!("[SECRET_{secret_count}]")
            }
            PiiKind::Phone => {
                counts.phone += 1;
                format!("[PHONE_{}]", counts.phone)
            }
            PiiKind::TaxId => {
                counts.tax_id += 1;
                format!("[TAX_ID_{}]", counts.tax_id)
            }
            PiiKind::BankAcct => {
                counts.bank_acct += 1;
                format!("[BANK_ACCT_{}]", counts.bank_acct)
            }
            PiiKind::Otp => {
                counts.otp += 1;
                format!("[OTP_{}]", counts.otp)
            }
            PiiKind::IdCard => {
                counts.id_card += 1;
                format!("[ID_CARD_{}]", counts.id_card)
            }
            PiiKind::Address => {
                counts.address += 1;
                format!("[ADDR_{}]", counts.address)
            }
        };
        out.push_str(&placeholder);
        cursor = span.end;
    }
    out.push_str(&input[cursor..]);

    let total_replacements = counts.phone
        + counts.tax_id
        + counts.bank_acct
        + counts.otp
        + counts.id_card
        + counts.address
        + secret_count;

    RedactResult {
        text: out,
        counts,
        total_replacements,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn redacts_all_six_classes_and_preserves_false_positives() {
        let input = "电话13800138000，PO#13800138000，订单号: 13800138000，SN13800138000，型号SK27，日期2026-12-20，税号: 91310000MA1FL1234X，公户: 6222021001123456789，验证码 482910，校验码 12345678901234567890，身份证 110101199001011237，收货地址: 上海市浦东新区张江路88号";
        let res = redact(input);
        assert_eq!(res.counts.phone, 1);
        assert_eq!(res.counts.tax_id, 1);
        assert_eq!(res.counts.bank_acct, 1);
        assert_eq!(res.counts.otp, 1);
        assert_eq!(res.counts.id_card, 1);
        assert_eq!(res.counts.address, 1);
        assert!(res.text.contains("PO#13800138000"));
        assert!(res.text.contains("订单号: 13800138000"));
        assert!(res.text.contains("SN13800138000"));
        assert!(res.text.contains("SK27"));
        assert!(res.text.contains("2026-12-20"));
        assert!(res.text.contains("12345678901234567890"));
        assert!(!res.text.contains("91310000MA1FL1234X"));
        assert!(!res.text.contains("6222021001123456789"));
        assert!(!res.text.contains("482910"));
        assert!(!res.text.contains("110101199001011237"));
    }

    #[test]
    fn redacts_tokens_credentials_url_secrets_and_preserves_benign_text() {
        let fake_bearer = format!("{}.payload.sig", "eyJhbGciOiJIUzI1NiJ9");
        let fake_basic = "dXNlcjpwYXNzMTIz";
        let fake_sk = format!("{}-{}", "sk", "test1234567890abcdef");
        let fake_gh = format!("{}_{}", "ghp", "123456789012345678901234");
        let fake_pat = format!("{}_{}", "github_pat", "123456789012345678901234");
        let fake_slack = format!("{}-{}", "xoxb", "1234567890-abcdef1234");
        let fake_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let input = format!(
            "Authorization: Bearer {fake_bearer} Basic {fake_basic} key={fake_sk} gh={fake_gh} pat={fake_pat} slack={fake_slack} aws={fake_aws} password=\"Sup3rSecret!\" https://alice:hunter2@api.example.com/v1?api_key=abc999&apikey=xyz789&ok=1 \"status_code\": 200 normal report"
        );
        let res = redact(&input);
        for leaked in [
            fake_bearer.as_str(),
            fake_basic,
            fake_sk.as_str(),
            fake_gh.as_str(),
            fake_pat.as_str(),
            fake_slack.as_str(),
            fake_aws.as_str(),
            "Sup3rSecret!",
            "alice:hunter2",
            "abc999",
            "xyz789",
        ] {
            assert!(
                !res.text.contains(leaked),
                "leaked secret: {leaked} in {}",
                res.text
            );
        }
        assert!(res.text.contains("\"status_code\": 200 normal report"));
        assert!(res.text.contains("&ok=1"));
        assert!(res.text.contains("[SECRET_"));
    }
}
