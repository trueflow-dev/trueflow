#!/bin/sh
set -eu

die() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

if [ $# -ne 1 ]; then
  printf 'usage: %s ARTIFACT_TARBALL\n' "$0" >&2
  exit 1
fi

ARTIFACT_TARBALL=$1
[ -f "$ARTIFACT_TARBALL" ] || die "artifact not found: $ARTIFACT_TARBALL"

have_command() {
  command -v "$1" >/dev/null 2>&1
}

cleanup() {
  if [ -n "${STAGE_DIR:-}" ] && [ -d "$STAGE_DIR" ] && have_command trash; then
    trash "$STAGE_DIR" >/dev/null 2>&1 || true
  fi
}

STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/trueflow-release-smoke.XXXXXX")
trap cleanup EXIT INT TERM
PACKAGE_DIR="$STAGE_DIR/package"
REPO_DIR="$STAGE_DIR/repo"
HOME_DIR="$STAGE_DIR/home"
OUTPUT_JSON="$STAGE_DIR/review.json"
mkdir -p "$PACKAGE_DIR" "$REPO_DIR/src" "$HOME_DIR"

tar -xzf "$ARTIFACT_TARBALL" -C "$PACKAGE_DIR"

BINARY_PATH="$PACKAGE_DIR/trueflow"
README_PATH="$PACKAGE_DIR/README.md"
LICENSE_PATH="$PACKAGE_DIR/LICENSE"

[ -f "$BINARY_PATH" ] || die "packaged binary missing at $BINARY_PATH"
[ -f "$README_PATH" ] || die "packaged README missing at $README_PATH"
[ -f "$LICENSE_PATH" ] || die "packaged LICENSE missing at $LICENSE_PATH"

printf '==> checking trueflow --version\n'
HOME="$HOME_DIR" "$BINARY_PATH" --version >/dev/null

cat > "$REPO_DIR/src/lib.rs" <<'EOF'
pub struct Widget {
    pub name: String,
}

impl Widget {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}
EOF

printf '==> checking trueflow review --all --json\n'
(
  cd "$REPO_DIR"
  HOME="$HOME_DIR" "$BINARY_PATH" review --all --json > "$OUTPUT_JSON"
)

grep -q '"blocks"' "$OUTPUT_JSON" || die "review output did not contain block data"

printf '==> smoke test passed for %s\n' "$ARTIFACT_TARBALL"
