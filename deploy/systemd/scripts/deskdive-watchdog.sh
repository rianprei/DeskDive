#!/bin/sh
# Watchdog DeskDive<->Muse: checa DeskDive GUI, STT e proxy muse-bridge-http (/healthz).
# Sem args: revive silenciosamente o que caiu (log em ~/.local/state/deskdive-watchdog.log).
# --check: dry-run, so reporta; exit 0 se tudo ok, 1 se algo caiu.
MODE=heal
[ "$1" = "--check" ] && MODE=check
STATE="$HOME/.local/state"
mkdir -p "$STATE"
LOG="$STATE/deskdive-watchdog.log"
fail=0
say() { [ "$MODE" = check ] && echo "$*"; }
log() { [ "$MODE" = check ] || echo "$(date '+%F %T') $*" >>"$LOG"; }
act() {
  desc="$1"; shift
  if [ "$MODE" = check ]; then say "WOULD: $desc"; return 0; fi
  log "$desc"
  "$@" >>"$LOG" 2>&1
}
exec 9>"$STATE/deskdive-watchdog.lock"
flock -n 9 || exit 0
deskdive_alive() { pgrep -f '^/home/rianprei/.local/bin/deskdive run' >/dev/null 2>&1; }
stt_ok() {
  systemctl --user is-active --quiet deskdive-stt.service || return 1
  # Graca pos-start: carregar o modelo leva ~30s; sem isto o watchdog
  # pode reiniciar o STT no meio da carga e criar loop.
  start_us=$(systemctl --user show deskdive-stt.service -p ActiveEnterTimestampMonotonic --value 2>/dev/null)
  up_s=$(cut -d. -f1 /proc/uptime)
  if [ -n "$start_us" ] && [ "$start_us" != 0 ]; then
    age=$((up_s - start_us / 1000000))
    [ "$age" -lt 90 ] && return 0
  fi
  # /health responde 200; a raiz responde 404 e qualquer codigo != 000
  # contava como ok na versao anterior (500 passava).
  code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 http://127.0.0.1:20140/health 2>/dev/null)
  [ "$code" = "200" ]
}
proxy_ok() {
  ( set -a; . "$HOME/.config/muse-cli-bridge/serve.env" 2>/dev/null; set +a
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 -H "Authorization: Bearer $MUSE2API_ADMIN_KEY" http://127.0.0.1:8765/healthz 2>/dev/null)
    [ "$code" = "200" ] )
}
# 1) DeskDive GUI. reset-failed antes: se a unit bateu no StartLimit
# (5/120s), um start puro falha para sempre; STT/proxy ja faziam isso.
if deskdive_alive; then
  say "ok: deskdive run vivo (pid $(pgrep -f '^/home/rianprei/.local/bin/deskdive run' | tr '\n' ' '))"
else
  fail=1; say "DOWN: nenhum processo 'deskdive run'"
  if systemctl --user is-active --quiet graphical-session.target; then
    if systemctl --user is-active --quiet deskdive.service; then
      act "deskdive.service ativo sem processo: restart" sh -c 'systemctl --user reset-failed deskdive.service 2>/dev/null; systemctl --user restart deskdive.service'
    else
      act "deskdive morto: start deskdive.service" sh -c 'systemctl --user reset-failed deskdive.service 2>/dev/null; systemctl --user start deskdive.service'
    fi
  else
    say "sem sessao grafica ativa: nao sobe DeskDive"
    log "deskdive morto mas sem sessao grafica; nao subiu"
  fi
fi
# 2) STT local
if stt_ok; then
  say "ok: deskdive-stt ativo e respondendo em 127.0.0.1:20140/health"
else
  fail=1; say "DOWN: deskdive-stt"
  act "STT caiu: restart deskdive-stt.service" sh -c 'systemctl --user reset-failed deskdive-stt.service 2>/dev/null; systemctl --user restart deskdive-stt.service'
fi
# 3) Proxy muse-bridge-http /healthz (key do serve.env, nunca impressa)
if proxy_ok; then
  say "ok: proxy 127.0.0.1:8765/healthz 200"
else
  fail=1; say "DOWN: proxy /healthz"
  act "proxy /healthz falhou: restart muse-bridge-http.service" sh -c 'systemctl --user reset-failed muse-bridge-http.service 2>/dev/null; systemctl --user restart muse-bridge-http.service'
fi
# Pos-revive: confirma (so no modo heal, se algo tinha caido)
if [ "$MODE" = heal ] && [ "$fail" = 1 ]; then
  sleep 5
  if deskdive_alive && stt_ok && proxy_ok; then
    log "pos-revive: tudo ok"
    exit 0
  fi
  log "pos-revive: ainda falhando (deskdive=$(deskdive_alive && echo ok || echo down) stt=$(stt_ok && echo ok || echo down) proxy=$(proxy_ok && echo ok || echo down))"
  exit 1
fi
exit "$fail"
