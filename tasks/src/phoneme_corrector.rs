use std::collections::{BTreeMap, BTreeSet};

use pinyin::ToPinyin;
use serde::{Deserialize, Serialize};
use workbench_core::config::VoiceConfig;

const INITIALS: &[&str] = &[
    "zh", "ch", "sh", "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x", "r",
    "z", "c", "s", "y", "w",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotwordTerm {
    pub from: String,
    pub to: String,
    pub score: f32,
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CorrectionResult {
    pub corrected_text: String,
    pub terms: Vec<HotwordTerm>,
    pub hint_terms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PhonemeUnit {
    Zh {
        initial: String,
        final_part: String,
        tone: u8,
    },
    Ascii(char),
    Other(char),
}

#[derive(Debug, Clone)]
struct DictEntry {
    canonical: String,
    canonical_lower: String,
    units: Vec<PhonemeUnit>,
    is_ascii_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HotwordDict {
    entries: Vec<DictEntry>,
    exact_aliases: Vec<(String, String)>,
    blacklist: BTreeSet<String>,
}

fn char_to_units(ch: char) -> PhonemeUnit {
    if ch.is_ascii_alphanumeric() || ch == '-' {
        return PhonemeUnit::Ascii(ch.to_ascii_lowercase());
    }
    if let Some(py) = ch.to_pinyin() {
        let raw = py.with_tone_num_end().trim().to_ascii_lowercase();
        let (letters, tone) = match raw.chars().last() {
            Some(d) if d.is_ascii_digit() => {
                let t = d.to_digit(10).unwrap_or(0) as u8;
                (&raw[..raw.len() - d.len_utf8()], t)
            }
            _ => (raw.as_str(), 0),
        };
        let initial = INITIALS
            .iter()
            .copied()
            .find(|init| letters.starts_with(init))
            .unwrap_or("");
        let final_part = &letters[initial.len()..];
        return PhonemeUnit::Zh {
            initial: initial.to_owned(),
            final_part: final_part.to_owned(),
            tone,
        };
    }
    PhonemeUnit::Other(ch)
}

fn text_to_units(s: &str) -> Vec<PhonemeUnit> {
    s.chars()
        .filter(|c| !c.is_whitespace() && !is_skip_punct(*c))
        .map(char_to_units)
        .collect()
}

fn is_skip_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '、'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '（'
            | '）'
            | '《'
            | '》'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | '"'
            | '\''
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '_'
            | '/'
    )
}

fn is_fuzzy_initial_pair(a: &str, b: &str) -> bool {
    let pair = if a <= b { (a, b) } else { (b, a) };
    matches!(
        pair,
        ("z", "zh") | ("c", "ch") | ("s", "sh") | ("l", "n") | ("f", "h")
    )
}

fn is_fuzzy_final_pair(a: &str, b: &str) -> bool {
    let pair = if a <= b { (a, b) } else { (b, a) };
    matches!(
        pair,
        ("an", "ang") | ("en", "eng") | ("in", "ing") | ("ian", "iang") | ("uan", "uang")
    )
}

fn unit_similarity(a: &PhonemeUnit, b: &PhonemeUnit) -> f32 {
    if a == b {
        return 1.0;
    }
    match (a, b) {
        (
            PhonemeUnit::Zh {
                initial: ia,
                final_part: fa,
                tone: ta,
            },
            PhonemeUnit::Zh {
                initial: ib,
                final_part: fb,
                tone: tb,
            },
        ) => {
            let mut cost = 0.0f32;
            if ia != ib {
                if is_fuzzy_initial_pair(ia, ib) {
                    cost += 0.06;
                } else {
                    cost += 0.55;
                }
            }
            if fa != fb {
                if is_fuzzy_final_pair(fa, fb) {
                    cost += 0.06;
                } else {
                    cost += 0.55;
                }
            }
            if *ta != 0 && *tb != 0 && ta != tb {
                cost += 0.04;
            }
            (1.0 - cost).clamp(0.0, 1.0)
        }
        (PhonemeUnit::Ascii(ca), PhonemeUnit::Ascii(cb)) if ca.eq_ignore_ascii_case(cb) => 1.0,
        _ => 0.0,
    }
}

fn equal_len_similarity(a: &[PhonemeUnit], b: &[PhonemeUnit]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let sum: f32 = a
        .iter()
        .zip(b.iter())
        .map(|(x, y)| unit_similarity(x, y))
        .sum();
    (sum / a.len() as f32).clamp(0.0, 1.0)
}

fn weighted_edit_distance(a: &[PhonemeUnit], b: &[PhonemeUnit]) -> f32 {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return m as f32;
    }
    if m == 0 {
        return n as f32;
    }
    let mut prev: Vec<f32> = (0..=m).map(|j| j as f32).collect();
    let mut cur = vec![0.0f32; m + 1];
    for i in 1..=n {
        cur[0] = i as f32;
        for j in 1..=m {
            let sub_cost = 1.0 - unit_similarity(&a[i - 1], &b[j - 1]);
            let del = prev[j] + 1.0;
            let ins = cur[j - 1] + 1.0;
            let sub = prev[j - 1] + sub_cost;
            cur[j] = del.min(ins).min(sub);
        }
        prev.copy_from_slice(&cur);
    }
    prev[m]
}

fn weighted_edit_similarity(a: &[PhonemeUnit], b: &[PhonemeUnit]) -> f32 {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return 1.0;
    }
    let max_len = n.max(m) as f32;
    (1.0 - weighted_edit_distance(a, b) / max_len).clamp(0.0, 1.0)
}

fn collect_entity_terms(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_entity_terms(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kt = k.trim();
                if matches!(
                    kt,
                    "name"
                        | "alias"
                        | "model"
                        | "product"
                        | "display_name"
                        | "title"
                        | "aliases"
                        | "models"
                        | "keywords"
                        | "terms"
                ) {
                    collect_entity_terms(v, out);
                }
            }
        }
        _ => {}
    }
}

pub fn build_hotword_dict(entities: Option<&serde_json::Value>, vcfg: &VoiceConfig) -> HotwordDict {
    let blacklist: BTreeSet<String> = vcfg
        .hotword_blacklist
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut raw_terms: Vec<String> = Vec::new();
    if let Some(root) = entities.and_then(|v| v.as_object()) {
        for key in [
            "products",
            "internal_team",
            "vendors",
            "suppliers",
            "customers",
        ] {
            if let Some(val) = root.get(key) {
                if let Some(obj) = val.as_object() {
                    for (k, v) in obj {
                        if !k.trim().is_empty() {
                            raw_terms.push(k.trim().to_owned());
                        }
                        collect_entity_terms(v, &mut raw_terms);
                    }
                } else {
                    collect_entity_terms(val, &mut raw_terms);
                }
            }
        }
    }

    for part in vcfg
        .hotwords_prompt
        .split([',', '，', ';', '；', '\n', '\r'])
    {
        let t = part.trim();
        if !t.is_empty() {
            raw_terms.push(t.to_owned());
        }
    }

    let mut alias_map: BTreeMap<String, String> = BTreeMap::new();
    for (canonical, aliases) in &vcfg.hotword_aliases {
        let canon = canonical.trim();
        if canon.chars().count() < 2 || blacklist.contains(&canon.to_ascii_lowercase()) {
            continue;
        }
        raw_terms.push(canon.to_owned());
        for alias in aliases {
            let a = alias.trim();
            if a.chars().count() < 2 {
                continue;
            }
            let a_lower = a.to_ascii_lowercase();
            if blacklist.contains(&a_lower) || a_lower == canon.to_ascii_lowercase() {
                continue;
            }
            alias_map.insert(a_lower, canon.to_owned());
        }
    }

    let mut seen_canon: BTreeSet<String> = BTreeSet::new();
    let mut entries = Vec::new();
    for term in raw_terms {
        let trimmed = term.trim();
        if trimmed.chars().count() < 2 {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if blacklist.contains(&lower) || !seen_canon.insert(lower.clone()) {
            continue;
        }
        let units = text_to_units(trimmed);
        if units.len() < 2 {
            continue;
        }
        let is_ascii_only = trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        entries.push(DictEntry {
            canonical: trimmed.to_owned(),
            canonical_lower: lower,
            units,
            is_ascii_only,
        });
    }
    entries.sort_by(|a, b| {
        b.units
            .len()
            .cmp(&a.units.len())
            .then_with(|| b.canonical.len().cmp(&a.canonical.len()))
    });

    let mut exact_aliases: Vec<(String, String)> = alias_map.into_iter().collect();
    exact_aliases.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));

    HotwordDict {
        entries,
        exact_aliases,
        blacklist,
    }
}

fn is_ascii_boundary_ok(text: &str, start_byte: usize, end_byte: usize, term: &str) -> bool {
    if !term.is_ascii() {
        return true;
    }
    let before_ok = text[..start_byte]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric());
    let after_ok = text[end_byte..]
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric());
    before_ok && after_ok
}

fn span_overlaps(used: &[(usize, usize)], start: usize, end: usize) -> bool {
    used.iter().any(|&(s, e)| start < e && end > s)
}

fn char_indices_non_skip(text: &str) -> (Vec<(usize, usize)>, Vec<PhonemeUnit>) {
    let mut spans = Vec::new();
    let mut units = Vec::new();
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() || is_skip_punct(ch) {
            continue;
        }
        spans.push((idx, idx + ch.len_utf8()));
        units.push(char_to_units(ch));
    }
    (spans, units)
}

pub fn correct_transcript(
    text: &str,
    dict: &HotwordDict,
    replace_thresh: f32,
    hint_thresh: f32,
) -> CorrectionResult {
    if text.is_empty() || (dict.entries.is_empty() && dict.exact_aliases.is_empty()) {
        return CorrectionResult {
            corrected_text: text.to_owned(),
            terms: Vec::new(),
            hint_terms: Vec::new(),
        };
    }

    let r_thresh = replace_thresh.clamp(0.0, 1.0);
    let h_thresh = hint_thresh.clamp(0.0, r_thresh);

    let mut used_spans: Vec<(usize, usize)> = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut terms: Vec<HotwordTerm> = Vec::new();
    let mut hint_set: BTreeSet<String> = BTreeSet::new();

    // 1. Exact alias pass (longest-first, score = 1.0, ASCII word-boundary safe).
    let text_lower = text.to_ascii_lowercase();
    for (alias_lower, canonical) in &dict.exact_aliases {
        if alias_lower.is_empty() || dict.blacklist.contains(alias_lower) {
            continue;
        }
        let mut search_from = 0usize;
        while search_from < text_lower.len() {
            let Some(rel) = text_lower[search_from..].find(alias_lower.as_str()) else {
                break;
            };
            let start = search_from + rel;
            let end = start + alias_lower.len();
            search_from = end;

            if !text.is_char_boundary(start)
                || !text.is_char_boundary(end)
                || span_overlaps(&used_spans, start, end)
                || !is_ascii_boundary_ok(text, start, end, alias_lower)
            {
                continue;
            }
            let from_text = text[start..end].to_owned();
            if from_text.eq_ignore_ascii_case(canonical) {
                continue;
            }
            used_spans.push((start, end));
            replacements.push((start, end, canonical.clone()));
            terms.push(HotwordTerm {
                from: from_text,
                to: canonical.clone(),
                score: 1.0,
                kind: "replaced".into(),
            });
        }
    }

    // 2. Fuzzy phoneme pass for Chinese spans (equal unit length) and ASCII/hyphenated tokens.
    let (char_spans, all_units) = char_indices_non_skip(text);
    for entry in &dict.entries {
        if dict.blacklist.contains(&entry.canonical_lower) {
            continue;
        }
        let target_len = entry.units.len();
        if entry.is_ascii_only {
            if target_len < 4 {
                continue;
            }
            // Scan contiguous ASCII alphanumeric/hyphen tokens (preserving e.g. "Wi-Fi").
            let bytes = text.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                if !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                    i += 1;
                    continue;
                }
                let mut start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                    i += 1;
                }
                let mut end = i;
                while start < end && bytes[start] == b'-' {
                    start += 1;
                }
                while end > start && bytes[end - 1] == b'-' {
                    end -= 1;
                }
                if end - start < 2 || span_overlaps(&used_spans, start, end) {
                    continue;
                }
                let word = &text[start..end];
                if word.eq_ignore_ascii_case(&entry.canonical)
                    || dict.blacklist.contains(&word.to_ascii_lowercase())
                {
                    continue;
                }
                let word_units = text_to_units(word);
                let dist = weighted_edit_distance(&word_units, &entry.units);
                if dist > 1.0 + f32::EPSILON {
                    continue;
                }
                let score = weighted_edit_similarity(&word_units, &entry.units);
                // Fuzzy 1-edit auto-replace only for >= 8-char ASCII codes; 4..7 chars emit hint only.
                if target_len >= 8 && score >= r_thresh {
                    used_spans.push((start, end));
                    replacements.push((start, end, entry.canonical.clone()));
                    terms.push(HotwordTerm {
                        from: word.to_owned(),
                        to: entry.canonical.clone(),
                        score,
                        kind: "replaced".into(),
                    });
                } else if score >= h_thresh && hint_set.insert(entry.canonical.clone()) {
                    terms.push(HotwordTerm {
                        from: word.to_owned(),
                        to: entry.canonical.clone(),
                        score,
                        kind: "hint".into(),
                    });
                }
            }
            continue;
        }

        if char_spans.len() < target_len {
            continue;
        }
        // Prevent 2-char Chinese false positives (e.g. 公司↔共识): require >= 0.98 for auto-replace.
        let zh_replace_thresh = if target_len == 2 {
            r_thresh.max(0.98)
        } else {
            r_thresh
        };
        for win_start in 0..=char_spans.len() - target_len {
            let win_spans = &char_spans[win_start..win_start + target_len];
            // Only slide across contiguous characters without embedded whitespace/punctuation gaps.
            let mut contiguous = true;
            for pair in win_spans.windows(2) {
                if pair[0].1 != pair[1].0 {
                    contiguous = false;
                    break;
                }
            }
            if !contiguous {
                continue;
            }
            let start = win_spans[0].0;
            let end = win_spans[target_len - 1].1;
            if span_overlaps(&used_spans, start, end) {
                continue;
            }
            let raw_span = &text[start..end];
            if raw_span.to_ascii_lowercase() == entry.canonical_lower
                || dict.blacklist.contains(&raw_span.to_ascii_lowercase())
            {
                continue;
            }
            let slice_units = &all_units[win_start..win_start + target_len];
            // Avoid matching unrelated ASCII/punctuation spans into a Chinese hotword.
            if slice_units
                .iter()
                .any(|u| matches!(u, PhonemeUnit::Other(_)))
            {
                continue;
            }
            let score = equal_len_similarity(slice_units, &entry.units);
            if score >= zh_replace_thresh {
                used_spans.push((start, end));
                replacements.push((start, end, entry.canonical.clone()));
                terms.push(HotwordTerm {
                    from: raw_span.to_owned(),
                    to: entry.canonical.clone(),
                    score,
                    kind: "replaced".into(),
                });
            } else if score >= h_thresh && hint_set.insert(entry.canonical.clone()) {
                terms.push(HotwordTerm {
                    from: raw_span.to_owned(),
                    to: entry.canonical.clone(),
                    score,
                    kind: "hint".into(),
                });
            }
        }
    }

    replacements.sort_by_key(|(start, _, _)| *start);
    let mut corrected = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in replacements {
        if start < cursor {
            continue;
        }
        corrected.push_str(&text[cursor..start]);
        corrected.push_str(&replacement);
        cursor = end;
    }
    corrected.push_str(&text[cursor..]);

    CorrectionResult {
        corrected_text: corrected,
        terms,
        hint_terms: hint_set.into_iter().collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn test_voice_cfg() -> VoiceConfig {
        VoiceConfig::default()
    }

    #[test]
    fn exact_alias_replaces_with_score_one_and_respects_ascii_boundary() {
        let mut vcfg = test_voice_cfg();
        vcfg.hotword_aliases
            .insert("AlphaCore".into(), vec!["阿尔法核".into(), "ac".into()]);
        let dict = build_hotword_dict(None, &vcfg);
        let res = correct_transcript(
            "我们讨论阿尔法核以及 ac 方案，不要改 back。",
            &dict,
            0.85,
            0.60,
        );
        assert_eq!(
            res.corrected_text,
            "我们讨论AlphaCore以及 AlphaCore 方案，不要改 back。"
        );
        assert!(res.terms.iter().any(|t| t.from == "阿尔法核"
            && t.to == "AlphaCore"
            && t.kind == "replaced"
            && (t.score - 1.0).abs() < 1e-4));
        assert!(res.terms.iter().all(|t| t.from != "ac" || t.score == 1.0));
    }

    #[test]
    fn homophone_fuzzy_replacement_and_mid_threshold_hint_only() {
        let mut vcfg = test_voice_cfg();
        vcfg.hotwords_prompt = "测试词, 单, 蓝天云".into();
        let dict = build_hotword_dict(None, &vcfg);

        // Single-char term "单" must be ignored.
        assert!(dict.entries.iter().all(|e| e.canonical != "单"));

        // Near homophone ("测式词" vs "测试词") >= 0.85 -> deterministic replacement.
        let rep = correct_transcript("今天验证测式词功能。", &dict, 0.85, 0.60);
        assert_eq!(rep.corrected_text, "今天验证测试词功能。");
        assert!(rep
            .terms
            .iter()
            .any(|t| t.from == "测式词" && t.to == "测试词" && t.kind == "replaced"));

        // 2 of 3 syllables match ("蓝田雨" vs "蓝天云") -> mid threshold emits hint WITHOUT mutating text.
        let hint = correct_transcript("看到蓝天松的状态", &dict, 0.85, 0.60);
        assert_eq!(hint.corrected_text, "看到蓝天松的状态");
        assert!(hint.hint_terms.contains(&"蓝天云".to_owned()));
        assert!(hint
            .terms
            .iter()
            .any(|t| t.to == "蓝天云" && t.kind == "hint"));
    }

    #[test]
    fn blacklist_blocks_replacement_and_entities_ignore_chat_names() {
        let mut vcfg = test_voice_cfg();
        vcfg.hotword_blacklist = vec!["测试词".into(), "badalias".into()];
        vcfg.hotword_aliases
            .insert("TargetModel".into(), vec!["badalias".into()]);
        let entities = serde_json::json!({
            "products": ["MODEL_X"],
            "chat_names": { "50000000001@chatroom": "杂项群名" }
        });
        let dict = build_hotword_dict(Some(&entities), &vcfg);
        assert!(dict.entries.iter().any(|e| e.canonical == "MODEL_X"));
        assert!(dict.entries.iter().all(|e| e.canonical != "杂项群名"));
        assert!(dict.entries.iter().all(|e| e.canonical != "测试词"));

        let res = correct_transcript("测试词 badalias", &dict, 0.85, 0.60);
        assert_eq!(res.corrected_text, "测试词 badalias");
        assert!(res.terms.is_empty());
    }

    #[test]
    fn two_char_chinese_and_short_ascii_hint_only_and_wifi_preserved() {
        let mut vcfg = test_voice_cfg();
        vcfg.hotwords_prompt = "公司, MODEL5, Wi-Fi, SuperLongCode".into();
        vcfg.hotword_aliases
            .insert("Wi-Fi".into(), vec!["wi-fii".into(), "无线网络".into()]);
        let dict = build_hotword_dict(None, &vcfg);

        // 2-char Chinese false positive: 公司 vs 共识 must NOT auto-replace (hint only).
        let zh_res = correct_transcript("双方达成共识", &dict, 0.85, 0.60);
        assert_eq!(zh_res.corrected_text, "双方达成共识");
        assert!(zh_res.hint_terms.contains(&"公司".to_owned()));
        assert!(zh_res
            .terms
            .iter()
            .any(|t| t.from == "共识" && t.to == "公司" && t.kind == "hint"));

        // Short ASCII (len 6 < 8) with 1 edit -> hint only, no mutation.
        let short_ascii = correct_transcript("检查 MODEL6 状态", &dict, 0.80, 0.60);
        assert_eq!(short_ascii.corrected_text, "检查 MODEL6 状态");
        assert!(short_ascii.hint_terms.contains(&"MODEL5".to_owned()));

        // Long ASCII (len >= 8) with 1 edit -> auto-replaces.
        let long_ascii = correct_transcript("检查 SuperLongCodx 状态", &dict, 0.85, 0.60);
        assert_eq!(long_ascii.corrected_text, "检查 SuperLongCode 状态");

        // Hyphenated Wi-Fi alias match works without breaking hyphenated token boundaries.
        let wifi = correct_transcript("请切换 wi-fii 连接", &dict, 0.85, 0.60);
        assert_eq!(wifi.corrected_text, "请切换 Wi-Fi 连接");
        assert!(wifi
            .terms
            .iter()
            .any(|t| t.from == "wi-fii" && t.to == "Wi-Fi" && t.kind == "replaced"));
    }
}
