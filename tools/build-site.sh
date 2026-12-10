#!/usr/bin/env bash
# Collect what the pages load into one folder, for a static host. Run
# tools/build-web.sh first. The layout is the repository's, because the pages find
# the firmware at ../firmware.
#
#   tools/build-site.sh DIR         # DIR must not exist yet
set -euo pipefail

site="${1:?usage: tools/build-site.sh DIR}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir "$site"
mkdir "$site/web" "$site/firmware"
cp -r "$root"/web/{assets,*.html,*.js,prime_wasm.wasm,disk.bin} "$site/web/"
cp "$root"/firmware/{armfir-2025-15270.elf,HPPrime_OS.img} "$site/firmware/"
cat > "$site/index.html" <<'HTML'
<!doctype html>
<html lang="en">
<meta charset="utf-8" />
<title>HP Prime</title>
<meta http-equiv="refresh" content="1; url=web/" />
<script>location.replace(`web/${location.search}`);</script>
<a href="web/">Open the calculator</a>
</html>
HTML
du -sh "$site"
