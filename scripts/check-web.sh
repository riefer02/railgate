#!/usr/bin/env bash
#
# Browser-source architecture. The rule is simple: TypeScript is the source,
# and every shipped JavaScript file is a generated artifact with a banner.
# Inline script in a compiled page is also a source leak, not a shortcut.

set -euo pipefail

cd "$(dirname "$0")/.."

architecture_label=web-architecture
# shellcheck source=scripts/architecture-checks.sh
source scripts/architecture-checks.sh

while IFS= read -r file; do
    if ! head -n 1 "$file" | grep -q 'Generated from web/src'; then
        report_violation "shipped JavaScript must be generated from web/src" "$file"
    fi
done < <(find src runtime/src -name '*.js' -not -path '*/target/*' -print)

matches=$(python3 - <<'PY'
from pathlib import Path
import re

problems = []
for root in ("src/admin/http", "runtime/src"):
    for path in Path(root).rglob("*.html"):
        text = path.read_text()
        for match in re.finditer(r"<script\b([^>]*)>", text, re.I | re.S):
            if not re.search(r"\bsrc\s*=", match.group(1), re.I):
                line = text.count("\n", 0, match.start()) + 1
                problems.append(f"{path}:{line}: inline script")
        for match in re.finditer(r"\son[a-z]+\s*=", text, re.I):
            line = text.count("\n", 0, match.start()) + 1
            problems.append(f"{path}:{line}: inline event handler")

print("\n".join(problems))
PY
)
if [ -n "$matches" ]; then
    report_violation "compiled pages must load an external script, not inline JavaScript" "$matches"
fi

matches=$(find web/src -name '*.js' -print)
if [ -n "$matches" ]; then
    report_violation "browser source belongs in web/src/*.ts" "$matches"
fi

if matches=$(grep -REn 'from "node:|require\("node:' web/src --include='*.ts'); then
    report_violation "browser source must not import Node built-ins" "$matches"
fi

finish_architecture_checks
