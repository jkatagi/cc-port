#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf '%s\n' \
    'Usage: install.sh [--from-source | --release] [--version vX.Y.Z]' \
    '                 [--install-dir DIR] [--dry-run] [-h | --help]' \
    '' \
    'Build from source inside a checkout; otherwise, install from GitHub Releases.' \
    'Use --version or CCPORT_VERSION to select a release tag.' \
    "The default destination is \$HOME/.local/bin. Override it with CCPORT_INSTALL_DIR." \
    'An existing regular ccport file is replaced. Shell configuration and credentials are untouched.'
}

fail() {
  printf 'ccport install: %s\n' "$*" >&2
  exit 1
}

need() {
  command -v "$1" >/dev/null 2>&1 || fail "$1 is required."
}

has_source() {
  [[ -n "$1" && -f "$1/Cargo.toml" && -f "$1/crates/ccport-cli/Cargo.toml" ]]
}

normalize_destination() {
  local path="$1" part normalized='' ancestors
  [[ "$path" != *:* && "$path" != *[[:cntrl:]]* ]] || fail 'The destination path cannot contain colons or control characters.'
  [[ "$path" = /* ]] || path="$(pwd -P)/$path"
  IFS=/ read -r -a ancestors <<< "$path"
  for part in "${ancestors[@]}"; do
    case "$part" in
      ''|.) ;;
      ..) fail "The destination path cannot contain '..'." ;;
      *) normalized="$normalized/$part" ;;
    esac
  done
  [[ -n "$normalized" ]] || fail 'The root directory cannot be used as the destination.'
  # Normalize only known system aliases provided by macOS.
  case "$normalized" in
    /tmp|/tmp/*) if [[ /tmp -ef /private/tmp ]]; then normalized="/private$normalized"; fi ;;
    /var|/var/*) if [[ /var -ef /private/var ]]; then normalized="/private$normalized"; fi ;;
  esac
  printf '%s\n' "$normalized"
}

is_user_private_group() {
  local dir_gid="$1" primary_gid user_name group_name entry members
  primary_gid="$(id -g)"
  [[ "$dir_gid" == "$primary_gid" ]] || return 1
  user_name="$(id -un)"
  group_name="$(id -gn)"
  [[ -n "$user_name" && "$user_name" == "$group_name" ]] || return 1
  if command -v getent >/dev/null 2>&1; then
    entry="$(getent group "$dir_gid" 2>/dev/null)" || return 1
  elif [[ -r /etc/group ]]; then
    entry="$(awk -F: -v g="$dir_gid" '$3 == g { print; exit }' /etc/group)"
    [[ -n "$entry" ]] || return 1
  else
    return 1
  fi
  members="${entry##*:}"
  if [[ -n "$members" && "$members" != "$user_name" ]]; then
    return 1
  fi
  [[ -r /etc/passwd ]] || return 1
  awk -F: -v g="$dir_gid" -v u="$user_name" '$4 == g && $1 != u { found = 1 } END { exit found + 0 }' /etc/passwd || return 1
}

dir_mode_is_safe() {
  local permissions="$1" dir_gid="$2"
  (( (permissions & 0002) == 0 )) || return 1
  if (( (permissions & 0020) == 0 )); then
    return 0
  fi
  is_user_private_group "$dir_gid"
}

check_destination() {
  local parent="$1" target="$1/ccport" uid owner group mode permissions sticky
  uid="$(id -u)"
  while [[ -n "$parent" ]]; do
    if [[ -L "$parent" || ( -e "$parent" && ! -d "$parent" ) ]]; then
      fail "The destination and its ancestors must be real directories: $parent"
    fi
    if [[ -d "$parent" ]]; then
      if [[ "$(uname -s)" == Darwin ]]; then
        owner="$(stat -f '%u' "$parent")"
        group="$(stat -f '%g' "$parent")"
        mode="$(stat -f '%Lp' "$parent")"
      else
        owner="$(stat -c '%u' "$parent")"
        group="$(stat -c '%g' "$parent")"
        mode="$(stat -c '%a' "$parent")"
      fi
      permissions=$((8#$mode))
      sticky=$((permissions & 01000))
      if [[ "$parent" == "$1" ]]; then
        [[ "$owner" == "$uid" ]] || fail "The destination must be owned by the effective user: $parent"
        dir_mode_is_safe "$permissions" "$group" || fail "The destination must not be group- or world-writable: $parent (run 'chmod go-w \"$parent\"' or choose another --install-dir)"
      elif [[ "$owner" == 0 ]] && (( (permissions & 0022) == 0 || sticky != 0 )); then
        : # Trust root-owned, non-writable ancestors and sticky system temp directories.
      elif [[ "$owner" == "$uid" ]]; then
        dir_mode_is_safe "$permissions" "$group" || fail "An ancestor owned by the effective user must not be group- or world-writable: $parent (run 'chmod go-w \"$parent\"' or choose another --install-dir)"
      else
        fail "An ancestor must be owned by the effective user or be a trusted root directory: $parent"
      fi
    fi
    [[ "$parent" == / || "$parent" != */* ]] && break
    parent="${parent%/*}"
    [[ -n "$parent" ]] || parent=/
  done
  if [[ -L "$target" || ( -e "$target" && ! -f "$target" ) ]]; then
    fail "Refusing to replace a symlink or non-regular file: $target"
  fi
}

release_target() {
  local machine
  machine="$(uname -m)"
  case "$1/$machine" in
    Darwin/arm64) printf '%s\n' aarch64-apple-darwin ;;
    Darwin/x86_64) printf '%s\n' x86_64-apple-darwin ;;
    Linux/x86_64|Linux/amd64) printf '%s\n' x86_64-unknown-linux-gnu ;;
    Linux/aarch64|Linux/arm64) printf '%s\n' aarch64-unknown-linux-gnu ;;
    *) fail "No release is available for this OS / CPU: $1 / $machine" ;;
  esac
}

verify_checksum() {
  local archive="$1" directory="$2" expected output actual
  # Match only the selected archive entry; never open paths from the manifest.
  expected="$(LC_ALL=C awk -v name="$archive" '
    substr($0, 65, 1) == " " && (substr($0, 66, 1) == " " || substr($0, 66, 1) == "*") && substr($0, 67) == name {
      count++
      digest = substr($0, 1, 64)
      if (digest !~ /^[0-9A-Fa-f]+$/) invalid = 1
    }
    END {
      if (count != 1 || invalid) exit 1
      print tolower(digest)
    }
  ' "$directory/SHA256SUMS")" || fail 'SHA256SUMS must contain exactly one valid entry for the selected archive.'
  if command -v sha256sum >/dev/null 2>&1; then
    output="$(sha256sum < "$directory/$archive")"
  elif command -v shasum >/dev/null 2>&1; then
    output="$(shasum -a 256 < "$directory/$archive")"
  else
    fail 'sha256sum or shasum is required.'
  fi
  actual="${output%% *}"
  [[ "$actual" == "$expected" ]] || fail "SHA-256 mismatch: $archive"
}

install_binary() (
  local binary="$1" destination="$2" os="$3" staged=''
  check_destination "$destination"
  (umask 0022 && mkdir -p -- "$destination")
  check_destination "$destination"
  cd -- "$destination"
  [[ "$(pwd -P)" == "$destination" ]] || fail 'The destination physical path does not match.'

  trap 'if [[ -n "$staged" ]]; then rm -f -- "$staged"; fi' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP
  staged="$(mktemp ./.ccport-install.XXXXXXXX)"
  install -m 0755 -- "$binary" "$staged"
  check_destination "$destination"
  case "$os" in
    Darwin) mv -fh -- "$staged" ./ccport ;;
    Linux) mv -fT -- "$staged" ./ccport ;;
  esac
  staged=''
)

on_path() {
  local destination="$1" entry entries="${PATH:-}:"
  while [[ -n "$entries" ]]; do
    entry="${entries%%:*}"
    entries="${entries#*:}"
    if [[ "${entry:-.}" -ef "$destination" ]]; then
      return 0
    fi
  done
  return 1
}

main() {
  local mode=auto destination="${CCPORT_INSTALL_DIR:-}" tag="${CCPORT_VERSION:-}" dry_run=false
  local os source_dir='' script_path="${BASH_SOURCE[0]:-}" base archive binary member
  local tag_pattern='^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
  while (( $# > 0 )); do
    case "$1" in
      -h|--help) usage; return 0 ;;
      --from-source)
        [[ "$mode" != release ]] || fail '--from-source and --release cannot be used together.'
        mode=source ;;
      --release)
        [[ "$mode" != source ]] || fail '--from-source and --release cannot be used together.'
        mode=release ;;
      --install-dir|--version)
        (( $# >= 2 )) && [[ -n "$2" && "$2" != --* ]] || fail "A value is required for $1."
        if [[ "$1" == --install-dir ]]; then destination="$2"; else tag="$2"; fi
        shift ;;
      --dry-run) dry_run=true ;;
      *) fail "Unknown option: $1" ;;
    esac
    shift
  done
  if [[ -n "$tag" ]]; then
    [[ "$tag" =~ $tag_pattern ]] || fail 'Tag must use the vX.Y.Z format.'
    [[ "$mode" != source ]] || fail 'A release tag cannot be used with a source build.'
    mode=release
  fi
  if [[ "$mode" != release && -n "$script_path" && -f "$script_path" ]]; then
    source_dir="$(cd -- "$(dirname -- "$script_path")" && pwd -P)"
  fi
  if [[ "$mode" == auto ]]; then
    if has_source "$source_dir"; then mode=source; else mode=release; fi
  fi
  if [[ "$mode" == source ]] && ! has_source "$source_dir"; then
    source_dir="$(pwd -P)"
    has_source "$source_dir" || fail 'A cc-port checkout is required to build from source.'
  fi
  if [[ -z "$destination" ]]; then
    [[ -n "${HOME:-}" ]] || fail 'Set HOME or provide --install-dir.'
    destination="$HOME/.local/bin"
  fi
  destination="$(normalize_destination "$destination")"
  check_destination "$destination"
  os="$(uname -s)"
  [[ "$os" == Linux || "$os" == Darwin ]] || fail "Unsupported operating system: $os"

  if [[ "$mode" == source ]]; then
    if "$dry_run"; then
      printf 'Building from source and installing: %s -> %s/ccport\n' "$source_dir" "$destination"
      return 0
    fi
    need cargo
    (cd -- "$source_dir" && CARGO_TARGET_DIR="$source_dir/target" cargo build --release --locked -p ccport-cli)
    binary="$source_dir/target/release/ccport"
  else
    archive="ccport-$(release_target "$os").tar.gz" || exit 1
    if [[ -n "${CCPORT_RELEASE_BASE_URL:-}" ]]; then
      base="${CCPORT_RELEASE_BASE_URL%/}"
    elif [[ -n "$tag" ]]; then
      base="https://github.com/t3ta/cc-port/releases/download/$tag"
    else
      base='https://github.com/t3ta/cc-port/releases/latest/download'
    fi
    case "$base" in https://*|file://*) ;; *) fail 'The release source must use HTTPS or a local file:// URL.' ;; esac
    if "$dry_run"; then
      printf 'Verifying and installing release: %s/%s -> %s/ccport\n' "$base" "$archive" "$destination"
      return 0
    fi
    need curl
    need tar
    work_dir="$(mktemp -d "${TMPDIR:-/tmp}/ccport-install.XXXXXXXX")"
    trap 'rm -rf -- "$work_dir"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    curl -q -fsSL --globoff --proto '=https,file' --proto-redir '=https' --output "$work_dir/$archive" -- "$base/$archive"
    curl -q -fsSL --globoff --proto '=https,file' --proto-redir '=https' --output "$work_dir/SHA256SUMS" -- "$base/SHA256SUMS"
    verify_checksum "$archive" "$work_dir"
    member="$(tar -tzf "$work_dir/$archive" -- ccport)" || fail 'The archive does not contain ccport.'
    [[ "$member" == ccport ]] || fail 'The archive must contain exactly one ccport entry.'
    binary="$work_dir/ccport"
    # Extract only one file to stdout; never use archive paths for writes.
    tar -xOzf "$work_dir/$archive" -- ccport > "$binary"
    binary="$(cd -- "$work_dir" && pwd -P)/ccport"
  fi
  [[ -f "$binary" && ! -L "$binary" && -s "$binary" ]] || fail 'The ccport binary to install is missing.'
  install_binary "$binary" "$destination" "$os"
  printf 'Installed ccport: %s/ccport\n' "$destination"
  if ! on_path "$destination"; then
    printf "Add it to PATH with: export PATH=%q:\"\$PATH\"\n" "$destination"
  fi
  printf 'Check the version with: ccport --version\n'
}

main "$@"
