#!/usr/bin/env bash
# Open the deployed operator UI in agent-browser, authenticated.
#
# The dashboard at https://social.atento.vn/ sits behind nginx HTTP basic auth.
# agent-browser's own auth vault is form-based (`auth login` waits for a login
# form), which an HTTP challenge is not, so the supported path is to hand Chrome
# the pair with `set credentials` before it navigates. This script is that
# bridge: it reads the pair from the git-ignored credentials.yaml and drives the
# browser.
#
#     scripts/open-site.sh
#     scripts/open-site.sh https://social.atento.vn/status
#
# The credentials live beside the page token — never in the committed config,
# and never in git:
#
#     site:
#       user: atento
#       password: "..."
#
# Exit codes: 0 opened, 1 agent-browser failed, 2 no credentials configured.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
creds="${SOCIAL_BOT_CREDENTIALS:-$root/credentials.yaml}"
url="${1:-https://social.atento.vn/}"

if [[ ! -f "$creds" ]]; then
  echo "open-site: credentials.yaml not found at $creds" >&2
  exit 2
fi

# Read one key from the top-level `site:` block (the file is a small, flat
# YAML document; the app itself never reads this block).
read_site_key() {
  awk -v key="$1" '
    /^site:[[:space:]]*$/      { in_site = 1; next }
    in_site && /^[^[:space:]]/ { in_site = 0 }
    in_site {
      line = $0
      sub(/^[[:space:]]+/, "", line)
      if (index(line, key ":") == 1) {
        sub(/^[^:]*:[[:space:]]*/, "", line)
        sub(/[[:space:]]+#.*$/, "", line)
        gsub(/^"|"$/, "", line)
        print line
        exit
      }
    }
  ' "$creds"
}

user="$(read_site_key user)"
password="$(read_site_key password)"
if [[ -z "$user" || -z "$password" ]]; then
  echo "open-site: set site.user and site.password in $creds" >&2
  exit 2
fi

agent-browser set credentials "$user" "$password"
agent-browser open "$url"
