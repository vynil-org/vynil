#!/usr/bin/env bash
# Tests publish-box.sh with a fake container engine, one per scenario of
# .github/workflows/workflows.sdd. Exit 1 if any scenario fails.
set -euo pipefail

PUBLISH="$(cd "$(dirname "$0")" && pwd)/publish-box.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
failures=0

mkdir -p "$WORK/box"
printf 'metadata:\n  app_version: 0.0.1\n  name: demo\n' > "$WORK/box/package.yaml"
cp "$WORK/box/package.yaml" "$WORK/original.yaml"

# Records its arguments, and what the container would see in /src.
cat > "$WORK/engine" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$LOG/args"
for arg in "$@"; do
  case "$arg" in
    *:/src:ro) stat -c '%a' "${arg%:/src:ro}" > "$LOG/mode"; cp "${arg%:/src:ro}/package.yaml" "$LOG/package.yaml" ;;
  esac
done
exit "${ENGINE_STATUS:-0}"
FAKE
chmod +x "$WORK/engine"

expect() {
  if "${@:2}"; then echo "ok   - $1"; else echo "FAIL - $1"; failures=1; fi
}
run() {
  LOG="$WORK" CONTAINER="$WORK/engine" USERNAME=u PASSWORD=s3cret \
    bash "$PUBLISH" "$WORK/box" owner/repo/demo 1.2.3 owner/repo-agent >/dev/null 2>&1
}

expect "a package is published with the release version" run
expect "app_version is the release version" grep -qx '  app_version: 1.2.3' "$WORK/package.yaml"
expect "the agent image of the same release is used" grep -qx 'ghcr.io/owner/repo-agent:1.2.3' "$WORK/args"
expect "the package goes to its own repository" grep -qx 'owner/repo/demo' "$WORK/args"
expect "the source is readable by the agent user" grep -qx '755' "$WORK/mode"
expect "the password is not on the command line" bash -c "! grep -q s3cret '$WORK/args'"
expect "the repository sources are left untouched" cmp -s "$WORK/box/package.yaml" "$WORK/original.yaml"
fails() { ! ENGINE_STATUS=1 run; }
expect "a failed push fails the job" fails

exit "$failures"
