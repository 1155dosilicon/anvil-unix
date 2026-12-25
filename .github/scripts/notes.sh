#!/usr/bin/env bash
# Print the CHANGELOG section of one version, followed by install steps: notes.sh <version>
set -euo pipefail

version=$1
notes=$(awk -v heading="## $version" '
  /^## / { on = ($0 == heading || index($0, heading " ") == 1); next }
  on' CHANGELOG.md)
if [[ -z ${notes//[[:space:]]/} ]]; then
  echo "::error::CHANGELOG.md has no section for $version" >&2
  exit 1
fi
cat <<END
$notes

### Install (Linux x86_64, glibc 2.35 or newer)

\`\`\`bash
curl -fsSL https://github.com/${GITHUB_REPOSITORY:-1155dosilicon/anvil-unix}/releases/download/v$version/anvil-unix-linux-x86_64 -o anvil-unix
install -Dm755 anvil-unix ~/.local/bin/anvil-unix
anvil-unix doctor --smoke-test
anvil-unix agents setup --yes
\`\`\`
END
