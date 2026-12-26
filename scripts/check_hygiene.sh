#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

FAIL=0

scan_pattern() {
  local label="$1"
  local pattern="$2"
  local allow_regex="${3:-}"
  local extra_flags="${4:-}"
  local matches

  matches=$(grep -rnE ${extra_flags:+$extra_flags} \
    --exclude-dir=.git \
    --exclude-dir=target \
    --exclude-dir=.build \
    --exclude-dir=.swiftpm \
    --exclude-dir=DerivedData \
    --exclude-dir=dist.noindex \
    --exclude-dir=build.noindex \
    --exclude=check_hygiene.sh \
    --exclude='*.jpg' \
    --exclude='*.png' \
    --exclude='*.webp' \
    --exclude='*.pdf' \
    --exclude='*.sqlite' \
    --exclude='*.sqlite-*' \
    --exclude='*.db' \
    --exclude='*.db-*' \
    "$pattern" . || true)

  if [[ -n "$allow_regex" && -n "$matches" ]]; then
    matches=$(printf '%s\n' "$matches" | grep -Ev "$allow_regex" || true)
  fi

  if [[ -n "$matches" ]]; then
    echo "[HYGIENE FAIL] $label:" >&2
    printf '%s\n' "$matches" >&2
    FAIL=1
  fi
}

# 1. Hardcoded local macOS home paths (/Users/ or /Users/<name>)
scan_pattern "Hardcoded /Users/ path" '/Users/'

# 2. Personal workspace folder path leaks
scan_pattern "Personal workspace path leak" '工作/'

# 3. Real Feishu chat_id / open_id (allow oc_demo_* and ou_demo_*)
scan_pattern "Real Feishu chat_id (oc_*)" '\boc_[A-Za-z0-9_]{8,}' 'oc_demo_'
scan_pattern "Real Feishu open_id (ou_*)" '\bou_[A-Za-z0-9_]{8,}' 'ou_demo_'

# 4. Real WeChat @chatroom JIDs (allow synthetic 500000000xx@chatroom)
scan_pattern "Real WeChat @chatroom" '[0-9]{6,}@chatroom' '500000000[0-9]{2}@chatroom'

# 5. API keys / tokens / private key blocks
scan_pattern "API key / token" '(sk-[A-Za-z0-9]{20,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16})'
scan_pattern "Private key header" 'BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY'

# 6. Real mobile phone numbers (allow synthetic 13800138000 / 138000000xx / 139000000xx)
scan_pattern "Unmasked mobile phone" '\b1[3-9][0-9]{9}\b' '(13800138000|138000000[0-9]{2}|139000000[0-9]{2})'

# 7. Personal name / real company name leaks (case-insensitive)
scan_pattern "Personal name leak (colin)" 'colin' '' '-i'
scan_pattern "Company name leak (suntek)" 'suntek' '' '-i'

if [[ "$FAIL" -ne 0 ]]; then
  echo "Hygiene check FAILED." >&2
  exit 1
fi

echo "Hygiene check PASSED."
