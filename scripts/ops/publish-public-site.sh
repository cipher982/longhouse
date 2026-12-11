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
#   make public-site            build and publish
#   DRY=1 make public-site      build and stage locally, publish nothing
set -euo pipefail

HOST="${PUBLIC_SITE_HOST:-clifford}"
SITE_DIR="/home/drose/manual-apps/clifford-caddy/dynamic/longhouse-site"
CP_ENV="/home/drose/manual-apps/longhouse-control-plane/app.env"
ROOT="$(git rev-parse --show-toplevel)"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

(cd "$ROOT/web" && bun run build)
cp -a "$ROOT/web/dist/." "$STAGE/"

umami_id="$(ssh "$HOST" "grep -h '^CONTROL_PLANE_UMAMI_WEBSITE_ID=' $CP_ENV" | cut -d= -f2- | tr -d "'\"")"
umami_src="$(ssh "$HOST" "grep -h '^CONTROL_PLANE_UMAMI_SCRIPT_SRC=' $CP_ENV" | cut -d= -f2- | tr -d "'\"")"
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
test -f "$STAGE/_prerender/index.html" || { echo "no prerendered landing page in the build" >&2; exit 1; }

if [ -n "${DRY:-}" ]; then
  echo "staged in $STAGE (DRY=1: not published)"; ls "$STAGE"; exit 0
fi

# Upload beside the live copy, then swap, so a visitor never sees half a site.
tar -C "$STAGE" -czf - . | ssh "$HOST" "set -e
  sudo -n rm -rf '$SITE_DIR.new' '$SITE_DIR.old'
  sudo -n mkdir -p '$SITE_DIR.new'
  sudo -n tar -xzf - -C '$SITE_DIR.new'
  sudo -n chown -R 9999:root '$SITE_DIR.new'
  if sudo -n test -d '$SITE_DIR'; then sudo -n mv '$SITE_DIR' '$SITE_DIR.old'; fi
  sudo -n mv '$SITE_DIR.new' '$SITE_DIR'
  sudo -n rm -rf '$SITE_DIR.old'"
echo "published $(git -C "$ROOT" rev-parse --short HEAD) to $HOST:$SITE_DIR"
