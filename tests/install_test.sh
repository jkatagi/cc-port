#!/usr/bin/env bash
set -euo pipefail

repo_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
installer="$repo_dir/install.sh"
work_dir="$(mktemp -d)"
work_dir="$(cd -- "$work_dir" && pwd -P)"
trap 'rm -rf -- "$work_dir"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export HOME="$work_dir/home" TMPDIR="$work_dir/tmp"
unset CCPORT_INSTALL_DIR CCPORT_VERSION
mkdir -p "$HOME" "$TMPDIR" "$work_dir/release" "$work_dir/package"
export CCPORT_RELEASE_BASE_URL="file://$work_dir/release"

fail() {
  printf 'install_test: %s\n' "$*" >&2
  exit 1
}

expect_failure() {
  local pattern="$1"
  shift
  if "$@" > "$work_dir/failed.out" 2> "$work_dir/failed.err"; then
    fail "Command unexpectedly succeeded: $*"
  fi
  grep -Fq -- "$pattern" "$work_dir/failed.err" || {
    printf 'Expected message: %s\n' "$pattern" >&2
    cat "$work_dir/failed.err" >&2
    exit 1
  }
}

checksum() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$@"
  else
    shasum -a 256 "$@"
  fi
}

bash -n "$installer"
case "$(uname -s)/$(uname -m)" in
  Darwin/arm64) target=aarch64-apple-darwin ;;
  Darwin/x86_64) target=x86_64-apple-darwin ;;
  Linux/aarch64|Linux/arm64) target=aarch64-unknown-linux-gnu ;;
  Linux/x86_64|Linux/amd64) target=x86_64-unknown-linux-gnu ;;
  *) fail 'Unsupported test platform.' ;;
esac
archive="ccport-$target.tar.gz"
manifest="$work_dir/release/SHA256SUMS"
printf '%s\n' '#!/bin/sh' 'printf "%s\n" "ccport fixture"' > "$work_dir/package/ccport"
printf '%s\n' 'license fixture' > "$work_dir/package/LICENSE"
printf '%s\n' 'notice fixture' > "$work_dir/package/THIRD_PARTY_NOTICES.md"
tar -czf "$work_dir/release/$archive" -C "$work_dir/package" ccport LICENSE THIRD_PARTY_NOTICES.md
(cd -- "$work_dir/release" && checksum "$archive") > "$manifest"
cp "$manifest" "$work_dir/good-checksums"

# Help and dry-run do not create directories; releases can use a local source in tests.
"$installer" --help > "$work_dir/help.out"
grep -Fq -- '--from-source' "$work_dir/help.out"
"$installer" --release --dry-run > "$work_dir/dry.out"
grep -Fq "$CCPORT_RELEASE_BASE_URL/$archive" "$work_dir/dry.out"
[[ ! -e "$HOME/.local" ]] || fail 'Help or dry-run created the destination.'
(
  unset CCPORT_RELEASE_BASE_URL
  "$installer" --version v1.2.3 --dry-run
) > "$work_dir/tag.out"
grep -Fq "https://github.com/t3ta/cc-port/releases/download/v1.2.3/$archive" "$work_dir/tag.out"
expect_failure 'Tag must use' "$installer" --version ../evil
expect_failure 'Tag must use' env CCPORT_VERSION='v1.2.3/evil' "$installer"
expect_failure 'cannot be used together' "$installer" --from-source --release
[[ ! -e "$HOME/.local" ]] || fail 'Invalid arguments created the destination.'

# Reading from stdin, as outside a checkout, selects release installation.
(cd -- "$repo_dir" && bash < "$installer") > "$work_dir/stdin.out"
installed="$HOME/.local/bin/ccport"
[[ "$("$installed")" == 'ccport fixture' ]] || fail 'The installed ccport binary does not run.'
[[ "$(find "$installed" -perm 0755 -print)" == "$installed" ]] || fail 'The installed file mode is not 0755.'
grep -Fq 'export PATH=' "$work_dir/stdin.out"

custom="$work_dir/custom tools/bin"
mkdir -p "$custom"
printf '%s\n' 'old binary' > "$custom/ccport"
ln "$custom/ccport" "$work_dir/original-binary"
PATH="$custom:$PATH" CCPORT_INSTALL_DIR="$custom" "$installer" --release > "$work_dir/reinstall.out"
[[ "$("$custom/ccport")" == 'ccport fixture' ]] || fail 'Reinstallation failed.'
grep -Fxq 'old binary' "$work_dir/original-binary"
if grep -Fq 'export PATH=' "$work_dir/reinstall.out"; then fail 'The installer suggested adding a destination already in PATH.'; fi
grep -Fq 'ccport --version' "$work_dir/reinstall.out"

# Tampered or duplicate manifests must not create destinations or change existing binaries.
printf '%064d  %s\n' 0 "$archive" > "$manifest"
expect_failure 'SHA-256 mismatch' "$installer" --release --install-dir "$work_dir/rejected"
expect_failure 'SHA-256 mismatch' "$installer" --release --install-dir "$custom"
[[ ! -e "$work_dir/rejected" ]] || fail 'An invalid checksum created a destination.'
cmp "$work_dir/package/ccport" "$custom/ccport"
cp "$work_dir/good-checksums" "$manifest"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$work_dir/good-checksums" >> "$manifest"
expect_failure 'exactly one valid entry' "$installer" --release --install-dir "$custom"
cp "$work_dir/good-checksums" "$manifest"

# Unsafe ownership permissions must fail before creating or changing anything.
unsafe_destination="$work_dir/unsafe-destination"
mkdir "$unsafe_destination"
chmod 0777 "$unsafe_destination"
expect_failure 'must not be group- or world-writable' "$installer" --release --dry-run --install-dir "$unsafe_destination"
expect_failure 'must not be group- or world-writable' "$installer" --release --install-dir "$unsafe_destination"
[[ ! -e "$unsafe_destination/ccport" ]] || fail 'An unsafe destination was modified.'
chmod 0700 "$unsafe_destination"
unsafe_parent="$work_dir/unsafe-parent"
mkdir "$unsafe_parent"
chmod 0777 "$unsafe_parent"
expect_failure 'must not be group- or world-writable' "$installer" --release --install-dir "$unsafe_parent/new/bin"
[[ ! -e "$unsafe_parent/new" ]] || fail 'An unsafe ancestor caused destination directories to be created.'
chmod 0700 "$unsafe_parent"

# New destinations created under umask 0002 must succeed with non-group-writable modes.
(
  umask 0002
  "$installer" --release --install-dir "$work_dir/umask0002/nested/bin" >/dev/null
)
[[ "$("$work_dir/umask0002/nested/bin/ccport")" == 'ccport fixture' ]] || fail 'Install under umask 0002 failed.'
if [[ "$(uname -s)" == Darwin ]]; then
  created_mode="$(stat -f '%Lp' "$work_dir/umask0002/nested/bin")"
else
  created_mode="$(stat -c '%a' "$work_dir/umask0002/nested/bin")"
fi
(( (8#$created_mode & 0022) == 0 )) || fail "Created destination mode is too permissive: $created_mode"

# Mode 0775 is accepted only when the effective group is a private single-user group.
group_dir="$work_dir/group-writable"
mkdir "$group_dir"
chmod 0775 "$group_dir"
if [[ "$(id -un)" == "$(id -gn)" ]] && command -v getent >/dev/null 2>&1 \
  && [[ -r /etc/passwd ]] \
  && entry="$(getent group "$(id -g)" 2>/dev/null)" \
  && { members="${entry##*:}"; [[ -z "$members" || "$members" == "$(id -un)" ]]; } \
  && awk -F: -v g="$(id -g)" -v u="$(id -un)" '$4 == g && $1 != u { found = 1 } END { exit found + 0 }' /etc/passwd; then
  "$installer" --release --install-dir "$group_dir" >/dev/null
  [[ "$("$group_dir/ccport")" == 'ccport fixture' ]] || fail 'User Private Group 0775 install failed.'
else
  expect_failure 'must not be group- or world-writable' "$installer" --release --install-dir "$group_dir"
fi
chmod 0700 "$group_dir"

# Reject symlinks and non-regular files at the destination, its ancestors, and ccport itself.
ln -s "$custom" "$work_dir/linked-dir"
expect_failure 'must be real directories' "$installer" --release --install-dir "$work_dir/linked-dir/"
expect_failure 'must be real directories' "$installer" --release --install-dir "$work_dir/linked-dir/child"
[[ ! -e "$custom/child" ]] || fail 'The installer followed an ancestor symlink.'
mkdir "$work_dir/linked-bin" "$work_dir/non-file"
ln -s "$work_dir/missing" "$work_dir/linked-bin/ccport"
mkdir "$work_dir/non-file/ccport"
expect_failure 'non-regular file' "$installer" --release --install-dir "$work_dir/linked-bin"
expect_failure 'non-regular file' "$installer" --release --install-dir "$work_dir/non-file"
[[ -L "$work_dir/linked-bin/ccport" && ! -e "$work_dir/missing" ]] || fail 'The target symlink was modified.'

# Stub Cargo in source mode and verify its arguments and installation.
checkout="$work_dir/source tree"
mkdir -p "$checkout/crates/ccport-cli" "$work_dir/tools"
cp "$installer" "$checkout/install.sh"
touch "$checkout/Cargo.toml" "$checkout/crates/ccport-cli/Cargo.toml"
cat > "$work_dir/tools/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == "build --release --locked -p ccport-cli" ]]
[[ "$PWD" == "$FIXTURE_CHECKOUT" && "$CARGO_TARGET_DIR" == "$PWD/target" ]]
mkdir -p "$CARGO_TARGET_DIR/release"
cp "$FIXTURE_BINARY" "$CARGO_TARGET_DIR/release/ccport"
STUB
chmod +x "$work_dir/tools/cargo"
export FIXTURE_CHECKOUT="$checkout" FIXTURE_BINARY="$work_dir/package/ccport"
PATH="$work_dir/tools:$PATH" "$checkout/install.sh" --dry-run --install-dir "$work_dir/built" > "$work_dir/source-dry.out"
grep -Fq 'Building from source' "$work_dir/source-dry.out"
[[ ! -e "$work_dir/built" && ! -e "$checkout/target" ]] || fail 'Dry-run installed or built the binary.'
PATH="$work_dir/tools:$PATH" "$checkout/install.sh" --install-dir "$work_dir/built" >/dev/null
cmp "$work_dir/package/ccport" "$work_dir/built/ccport"

[[ -z "$(find "$TMPDIR" -mindepth 1 -print)" ]] || fail 'A temporary extraction directory was left behind.'
printf '%s\n' 'Installer tests passed.'
