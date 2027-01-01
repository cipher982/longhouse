#!/usr/bin/env bash
# Publish longhouse.ai: the web app's public pages (landing, docs, blog,
# changelog, security), prerendered at build time and served as static files by
# clifford-caddy. The account pages under longhouse.ai (/signup, /login,
# /dashboard, /auth/*, /terms, /privacy, ...) are the control plane's; Caddy
# proxies those (~/git/me clifford-proxy dynamic/longhouse.caddy).
#
# The page runs in the app's "demo" mode, which is the public-site mode: no
# sign-in, marketing routes only. config.js stands in for the one a Longhouse
# server writes (serve_config_js in server/zerg/main.py). Analytics report to
# the control plane's Umami website, so one funnel covers site and signup.
#
# Each publish is a release directory named by its short SHA beside the live
# site, and `longhouse-site` is a relative symlink to one of them, switched with
# one rename. Caddy mounts the dynamic directory as /dynamic, so the relative
# target resolves inside the container too. After the switch the script checks
# the live site; if that fails it switches the symlink back to the previous
# release, checks that, and exits non-zero. Only a verified publish prunes old
# releases, keeping the newest three and always the live and previous one, so
# republishing an old commit switches back to its release.
#
#   make public-site            build, publish and verify the live page
#   DRY=1 make public-site      build and stage locally, publish nothing
set -euo pipefail

HOST="${PUBLIC_SITE_HOST:-clifford}"
SITE_URL="${PUBLIC_SITE_URL:-https://longhouse.ai}"
# These two paths are overridable only to rehearse a publish against a scratch
# directory with stand-in ssh and sudo.
DYNAMIC_DIR="${PUBLIC_SITE_DYNAMIC_DIR:-/home/drose/manual-apps/clifford-caddy/dynamic}"
SITE_LINK="$DYNAMIC_DIR/longhouse-site"
RELEASES_NAME="longhouse-site-releases"
RELEASES_DIR="$DYNAMIC_DIR/$RELEASES_NAME"
KEEP_RELEASES=3
CP_ENV="${PUBLIC_SITE_CP_ENV:-/home/drose/manual-apps/longhouse-control-plane/app.env}"
ROOT="$(git rev-parse --show-toplevel)"
SHA="$(git -C "$ROOT" rev-parse HEAD)"
SHORT_SHA="$(git -C "$ROOT" rev-parse --short=12 HEAD)"

# Only a clean commit that is on origin/main may go live, so the page's build
# commit always names code anyone can check out.
publish_problems() {
  if [ -n "$(git -C "$ROOT" status --porcelain)" ]; then
    echo "the checkout has uncommitted changes (git status --porcelain is not empty)"
  fi
  git -C "$ROOT" fetch -q origin main 2>/dev/null || echo "could not fetch origin/main"
  if ! git -C "$ROOT" merge-base --is-ancestor "$SHA" origin/main 2>/dev/null; then
    echo "HEAD $SHORT_SHA is not contained in origin/main"
  fi
}
problems="$(publish_problems)"
if [ -n "$problems" ]; then
  if [ -z "${DRY:-}" ]; then
    echo "refusing to publish:" >&2
    echo "$problems" | sed 's/^/  - /' >&2
    exit 1
  fi
  echo "DRY=1: a real publish would refuse:"
  echo "$problems" | sed 's/^/  - /'
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

(cd "$ROOT/web" && bun run build)
cp -a "$ROOT/web/dist/." "$STAGE/"
# IndexNow verifies changed URLs against this release's public proof file.
# Keep it out of the web bundle served by self-hosted instances.
openssl rand -hex 16 > "$STAGE/indexnow.txt"
test -f "$STAGE/_prerender/index.html" || { echo "no prerendered landing page in the build" >&2; exit 1; }
grep -q "name=\"longhouse-build-commit\" content=\"$SHA\"" "$STAGE/_prerender/index.html" \
  || { echo "the built landing page does not carry build commit $SHA" >&2; exit 1; }

if [ -n "${DRY:-}" ]; then
  umami_id="DRY-RUN"
  umami_src=""
else
  umami_id="$(ssh "$HOST" "grep -h '^CONTROL_PLANE_UMAMI_WEBSITE_ID=' $CP_ENV" | cut -d= -f2- | tr -d "'\"")"
  umami_src="$(ssh "$HOST" "grep -h '^CONTROL_PLANE_UMAMI_SCRIPT_SRC=' $CP_ENV" | cut -d= -f2- | tr -d "'\"")"
fi
cat > "$STAGE/config.js" <<JS
window.API_BASE_URL="/api";
window.WS_BASE_URL="";
window.__APP_MODE__="demo";
window.__SINGLE_TENANT__=false;
window.__GOOGLE_CLIENT_ID__="";
window.__EMBEDDINGS_AVAILABLE__=false;
window.__UMAMI_WEBSITE_ID__="${umami_id}";
window.__UMAMI_SCRIPT_SRC__="${umami_src}";
window.__UMAMI_DOMAINS__="longhouse.ai";
window.__UMAMI_TAG__="prod";
JS

if [ -n "${DRY:-}" ]; then
  echo "staged $SHORT_SHA in $STAGE (DRY=1: not published)"
  echo "would upload to $HOST:$RELEASES_DIR/$SHORT_SHA and point $SITE_LINK at $RELEASES_NAME/$SHORT_SHA"
  ls "$STAGE"
  exit 0
fi

# The site directory is root-only on clifford, so each remote step runs as root
# in one shell; stdin (the tarball, for the upload) passes through to it.
remote_root() {
  ssh "$HOST" "sudo -n bash -c $(printf '%q' "$1")"
}

# Print the hashed asset that proves what visitors get: the page names the
# expected build commit (any commit when none is given) and one of its hashed
# /assets/*.js files loads. On failure print the reason and return 1.
verify_live() {
  local expect="$1" page="" live_commit="" asset="" attempt
  for attempt in 1 2 3 4 5 6 7 8 9 10; do
    page="$(curl -fsS --max-time 10 "$SITE_URL/?publish-check=$SHORT_SHA-$attempt" || true)"
    live_commit="$(printf '%s' "$page" | sed -n 's/.*<meta name="longhouse-build-commit" content="\([^"]*\)".*/\1/p' | head -n 1)"
    if [ -n "$page" ] && { [ -z "$expect" ] || [ "$live_commit" = "$expect" ]; }; then
      break
    fi
    sleep 1
  done
  if [ -z "$page" ]; then
    echo "$SITE_URL/ did not load"
    return 1
  fi
  if [ -n "$expect" ] && [ "$live_commit" != "$expect" ]; then
    echo "$SITE_URL/ serves build commit '${live_commit:-none}', expected $expect"
    return 1
  fi
  asset="$(printf '%s' "$page" | grep -o '/assets/[A-Za-z0-9._-]*\.js' | head -n 1 || true)"
  if [ -z "$asset" ]; then
    echo "$SITE_URL/ links no hashed /assets/*.js file"
    return 1
  fi
  if ! curl -fsS --max-time 10 -o /dev/null "$SITE_URL$asset"; then
    echo "$SITE_URL$asset did not load"
    return 1
  fi
  echo "$asset"
}

# The page's download links point at GitHub and Apple, not at this release, so
# a dead one warns instead of failing the publish.
check_download_links() {
  local page url dmg testflight
  page="$(curl -fsS --max-time 10 "$SITE_URL/" || true)"
  dmg="$(printf '%s' "$page" | grep -o 'https://github\.com/[^"]*\.dmg' | head -n 1 || true)"
  testflight="$(printf '%s' "$page" | grep -o 'https://testflight\.apple\.com/join/[A-Za-z0-9]*' | head -n 1 || true)"
  [ -n "$dmg" ] || echo "warning: the live page links no Mac app (.dmg)" >&2
  [ -n "$testflight" ] || echo "warning: the live page links no TestFlight invite" >&2
  for url in $dmg $testflight; do
    if curl -fsSIL --max-time 15 -o /dev/null "$url"; then
      echo "link ok: $url"
    else
      echo "warning: $url does not resolve (HEAD, following redirects)" >&2
    fi
  done
}

# 1. Upload into a partial directory, rename it to the release once complete,
# then switch the symlink with one rename(2). The first run moves the old real
# directory aside as a legacy release. The step reports the release it
# replaced and that release's build commit as `previous=` and
# `previous-commit=` lines, for the rollback below.
SWITCH="set -euo pipefail
  cd '$DYNAMIC_DIR'
  mkdir -p '$RELEASES_NAME'
  chown 9999:root '$RELEASES_NAME'
  release='$RELEASES_NAME/$SHORT_SHA'
  if test -d \"\$release\"; then
    echo \"release $SHORT_SHA already on $HOST; switching to it\"
    cat >/dev/null
  else
    partial='$RELEASES_NAME/.partial-$SHORT_SHA'
    rm -rf \"\$partial\"
    mkdir -p \"\$partial\"
    tar -xzf - -C \"\$partial\"
    chown -R 9999:root \"\$partial\"
    mv -T \"\$partial\" \"\$release\"
  fi
  touch \"\$release\"
  previous=''
  if test -L longhouse-site; then
    previous=\"\$(readlink longhouse-site)\"
  elif test -d longhouse-site; then
    previous='$RELEASES_NAME/legacy-'\$(date -u +%Y%m%dT%H%M%SZ)
    echo \"moving the old site directory to \$previous\"
    mv -T longhouse-site \"\$previous\"
  fi
  echo \"previous=\$previous\"
  if test -n \"\$previous\" && test -f \"\$previous/_prerender/index.html\"; then
    echo \"previous-commit=\$(grep -o 'longhouse-build-commit\\\" content=\\\"[0-9a-f]*' \"\$previous/_prerender/index.html\" | head -n 1 | sed 's/.*content=.//')\"
  fi
  ln -sfn \"\$release\" longhouse-site.next
  mv -T longhouse-site.next longhouse-site
  echo \"live: longhouse-site -> \$(readlink longhouse-site)\""
switch_out="$(tar -C "$STAGE" -czf - . | remote_root "$SWITCH")"
printf '%s\n' "$switch_out" | grep -v '^previous' || true
previous="$(printf '%s\n' "$switch_out" | sed -n 's/^previous=//p' | tail -n 1)"
previous_commit="$(printf '%s\n' "$switch_out" | sed -n 's/^previous-commit=//p' | tail -n 1)"
echo "previous release: ${previous:-none}${previous_commit:+ (build $previous_commit)}"

# 2. Verify. On failure, switch back to the previous release, move the failed
# one aside so the next run uploads it fresh, and verify the previous one.
if ! verified="$(verify_live "$SHA")"; then
  echo "verify failed: $verified" >&2
  if [ -z "$previous" ] || [ "$previous" = "$RELEASES_NAME/$SHORT_SHA" ]; then
    echo "no other release to roll back to; $SHORT_SHA stays live" >&2
    exit 1
  fi
  ROLLBACK="set -euo pipefail
    cd '$DYNAMIC_DIR'
    test -d '$previous' || { echo 'previous release $previous is gone' >&2; exit 1; }
    ln -sfn '$previous' longhouse-site.next
    mv -T longhouse-site.next longhouse-site
    echo \"rolled back: longhouse-site -> \$(readlink longhouse-site)\"
    rm -rf '$RELEASES_NAME/.bad-$SHORT_SHA'
    mv -T '$RELEASES_NAME/$SHORT_SHA' '$RELEASES_NAME/.bad-$SHORT_SHA'
    echo 'moved the failed release to $RELEASES_NAME/.bad-$SHORT_SHA, so a retry uploads it again'"
  remote_root "$ROLLBACK" >&2
  if again="$(verify_live "$previous_commit")"; then
    echo "ROLLED BACK: $SHORT_SHA failed verification, so $SITE_URL/ serves the previous release $previous again (build ${previous_commit:-unknown})" >&2
  else
    echo "ROLLED BACK to $previous, but it does not verify either: $again" >&2
  fi
  exit 1
fi

# 3. Only a verified publish prunes: keep the newest releases, and never the
# live or the previous one. Dot directories (.partial-* uploads) are skipped.
PRUNE="set -euo pipefail
  cd '$RELEASES_DIR'
  live=\"\$(basename \"\$(readlink ../longhouse-site)\")\"
  previous=\"\$(basename '${previous:-none}')\"
  ls -1t | tail -n +$((KEEP_RELEASES + 1)) | while read -r old; do
    case \"\$old\" in .*) continue ;; esac
    if [ \"\$old\" != \"\$live\" ] && [ \"\$old\" != \"\$previous\" ]; then
      echo \"removing old release \$old\"
      rm -rf -- \"\$old\"
    fi
  done"
remote_root "$PRUNE"

check_download_links
echo "published $SHORT_SHA to $HOST:$RELEASES_DIR/$SHORT_SHA; $SITE_URL/ serves $SHA and $verified loads"
