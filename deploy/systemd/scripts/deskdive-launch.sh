#!/bin/sh
# DeskDive launcher (log persistente, guarda anti-duplicata, revive rapido)
#
# Sem exec de proposito: o MainPID da unit e o kitty, e ele sobrevive a
# morte do deskdive (provado 2026-12-26: kill -9 no deskdive, kitty vivo,
# Restart=on-failure nao dispara, residente fora ate o watchdog de 2min).
# Aqui, quando o deskdive sai, matamos o kitty pai e saimos com erro:
# o systemd religa em RestartSec=5. Saida limpa tambem religa (residente
# nao morre por quit; para parar de verdade: systemctl --user stop
# deskdive.service, e o watchdog religa em <=2min se a sessao grafica
# estiver ativa).
mkdir -p "$HOME/.local/state"
LOG="$HOME/.local/state/deskdive.log"
if pgrep -f '^/home/rianprei/.local/bin/deskdive run' >/dev/null 2>&1; then
  echo "$(date '+%F %T') deskdive-launch: ja existe 'deskdive run' vivo, nao duplicando" >>"$LOG"
  exit 0
fi
echo "$(date '+%F %T') deskdive-launch: subindo deskdive run --dev --session hybrid" >>"$LOG"
"$HOME/.local/bin/deskdive" run --dev --session hybrid >>"$LOG" 2>&1
rc=$?
echo "$(date '+%F %T') deskdive-launch: deskdive saiu rc=$rc; derrubando kitty pai p/ Restart religa" >>"$LOG"
parent_comm=$(cat "/proc/$PPID/comm" 2>/dev/null)
[ "$parent_comm" = "kitty" ] && kill -9 "$PPID" 2>/dev/null
[ "$rc" = 0 ] && rc=1
exit "$rc"
