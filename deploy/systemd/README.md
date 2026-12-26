# DeskDive + bridge: autostart e robustez (systemd user)

Units e scripts que mantem o residente de pe no PC do Rian, versionados
sem nenhum valor de `Environment=`/credencial (esses ficam so na maquina).

## Ordem de subida (provada no boot de 2026-12-26)

Linger ligado (`loginctl show-user $USER -p Linger` = yes), entao o
`default.target` do user manager sobe no boot, antes do login grafico:

1. Boot 11:33:52 -> 11:34:01 `deskdive-stt`, `muse-bridge-http`,
   `muse-cli-bridge` e os dois timers (watchdog/healthcheck, 2min).
2. Login grafico 11:42 -> 11:42:21 `deskdive.service`
   (`WantedBy`/`PartOf=graphical-session.target`,
   `After`/`Wants` STT + proxy) chega em `Listening` sem mao humana.
3. Antes do login o watchdog roda, ve STT/proxy ok e NAO sobe o DeskDive
   (sem sessao grafica) — comportamento correto, logado.

## Camadas de revive

- `Restart=on-failure/always` em cada unit (crash -> volta em 2-5s).
- `deskdive-watchdog.timer` (2min): DeskDive/STT/proxy mortos ou
  travados -> `reset-failed` + start/restart, com confirmacao pos-revive.
- `muse-bridge-healthcheck.timer` (2min): daemon do bridge inactive ->
  `reset-failed` + restart em toda rodada ate voltar.
- Nenhuma camada revive PC desligado: poweroff via KDE em
  2026-12-26 01:47:35 (`plasma-shutdown`) parou tudo; healthcheck e
  watchdog rodaram normalmente ate 01:47:23 e o boot seguinte foi
  11:33:52. Wake-on-LAN/religar e decisao do Rian, fora daqui.

## Correcoes desta frente (2026-12-26)

- `muse-cli-bridge.service`: `StartLimitIntervalSec=0` estava em
  `[Service]`, onde o systemd ignora a chave; movido para `[Unit]`.
- `deskdive-stt`/`muse-bridge-http`: `StartLimitIntervalSec=120` +
  `StartLimitBurst=5` em `[Unit]` (default 5/10s travava crash-loop).
- Healthcheck so reiniciava na transicao active->inactive; agora tenta
  em toda rodada com o daemon inactive, com `reset-failed`.
- Watchdog subia o DeskDive sem `reset-failed` (start-limit = morto
  para sempre) e aceitava qualquer HTTP do STT; agora reseta, exige
  `GET /health` = 200 e da 90s de graca pos-start (carga do modelo).
- O MainPID do DeskDive e o kitty, que sobrevive a morte do processo
  deskdive: `Restart=on-failure` nao disparava e o residente ficava
  fora ate o watchdog (ate 2min). Agora o launcher derruba o kitty pai
  quando o deskdive sai e a unit usa `Restart=always` (stop explicito
  e fim da sessao grafica continuam parando; fechar a janela religa
  em 5s). Provado: kill -9 -> Listening em 6s.

## Instalar/atualizar na maquina

```sh
cp deploy/systemd/*.service deploy/systemd/*.timer ~/.config/systemd/user/
cp deploy/systemd/scripts/* ~/.local/bin/ && chmod +x ~/.local/bin/deskdive-*.sh ~/.local/bin/muse-bridge-healthcheck
# Reponha os valores locais de Environment= em deskdive-stt.service e
# muse-bridge-http.service (e o serve.env, chmod 600) antes de religar.
systemctl --user daemon-reload
systemctl --user enable deskdive.service deskdive-stt.service muse-bridge-http.service muse-cli-bridge.service deskdive-watchdog.timer muse-bridge-healthcheck.timer
```

## Intervencao fisica: evdev vs XI2

XI2 raw no XWayland nao ve input com janela Wayland nativa focada.
Monitorar intervencao = ler evdev (`/dev/input/event*`); uinput e para
injetar, nao monitorar. Medido em 2026-12-26 sem sudo: teclado
SONiX (event3/event4) legivel via ACL `uaccess` da sessao ativa;
mouse Logitech (event6) NAO legivel. Ou seja: teclado da para ler ja,
mouse nao.

Se o Rian aprovar cobrir o mouse, o caminho recomendado e um helper
minimo privilegiado (servico de sistema Rust, `SupplementaryGroups=input`,
`DynamicUser=yes`, `ProtectSystem=strict`) que le evdev e emite so
"atividade em <timestamp>" num socket unix — nenhum codigo de
tecla/botao sai do helper. Instalacao (uma vez, sudo do Rian, so depois
de o helper existir no repo):

```sh
sudo install -m644 deskdive-input-helper.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now deskdive-input-helper.service
```

Alternativas piores: `sudo setfacl -m u:rianprei:r /dev/input/event6`
(vale ate reboot/replug, expoe teclas cruas ao processo) e grupo
`input` permanente (keylogger de todas as sessoes; nao recomendado).

## O que so o proximo login grafico prova

- DeskDive subir sozinho com DISPLAY/WAYLAND_DISPLAY da sessao nova e
  chegar em Listening (nesta frente: provado no boot/login de hoje e
  por stop/start controlado, sem logout forcado).
- ACL uaccess do teclado reaplicada na sessao nova.
