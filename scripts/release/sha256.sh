release_sha256() {
  local digest
  digest=$(sha256sum -- "$1" 2>/dev/null || shasum -a 256 -- "$1") || return
  digest=${digest%% *}
  if [[ ! "$digest" =~ ^[0-9a-f]{64}$ || ( $# -eq 2 && "$digest" != "${2-}" ) ]]; then
    printf '::error::SHA-256 check failed for %s\n' "$1" >&2
    return 1
  fi
  printf '%s\n' "$digest"
}
