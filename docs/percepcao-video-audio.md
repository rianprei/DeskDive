# Percepção vídeo+áudio (olhos+ouvidos no tempo)

Muse pensa, DeskDive executa/reporta pelo canal direto (`deskdive-tool`),
nunca kitty/HUD. Esta frente dá ao corpo percepção **fundida** de vídeo e
áudio: keyframes reais que o Muse olha, OCR, transcrição local com
timestamps e eventos sonoros, tudo numa timeline JSON sincronizada.

**Honestidade:** é percepção funcional (frames + transcrição + eventos),
não uma modalidade nativa de vídeo/áudio do modelo. O Muse "vê" as
imagens entregues e "ouve" via transcrição/eventos locais.

## Comandos

```bash
# Arquivo de vídeo/áudio -> timeline (cenas, frames, OCR, fala, sons)
deskdive-tool perceive analyze ~/Videos/clipe.mp4
deskdive-tool perceive analyze clipe.mp4 --max-frames 36 --lang pt
deskdive-tool perceive analyze clipe.mp4 --no-stt

# Captura segmentada de tela/janela + áudio (duração limitada, explícita)
deskdive-tool perceive capture --source screen --duration 15 --fps 1 --audio monitor
deskdive-tool perceive capture --source window --duration 10 --audio mic
deskdive-tool perceive capture --source screen --duration 10 --dry-run

# "O que acabou de acontecer": ring buffer, SÓ com ativação explícita
deskdive-tool watch start --source screen --audio monitor --retention 120 \
    --yes-i-want-recording
deskdive-tool watch status
deskdive-tool recent --seconds 60
deskdive-tool watch stop
deskdive-tool watch wipe
```

Saída: uma linha JSON com `timeline_path`, `contact_sheet` (grade de
keyframes com timestamps), `frames[]` (path+OCR de cada frame real),
`transcript[]` (`start/end/text`), `audio_events[]` não-silêncio,
`scenes_s`, `warnings`, `latency_s`. Artefatos em
`~/.local/state/deskdive-perceive/runs/<timestamp>-<tag>/`
(`timeline.json`, `frame_*.jpg`, `contact_sheet.jpg`, `audio_16k.wav`).

## Como funciona

- **Vídeo:** mudança de cena (`ffmpeg select='gt(scene,T)'`, T=0.35) +
  amostragem adaptativa (intervalo pela duração, keyframes de cena com
  prioridade, dedup 0.35 s, teto 60 frames, downscale ≤1280 px). OCR por
  frame com tesseract `por+eng` (psm 11).
- **Áudio:** 16 kHz mono; janelas de 0.1 s com RMS/ZCR/centroide
  espectral/tonalidade (numpy FFT; fallback Goertzel stdlib) classificam
  `silence|speech-like|music-like|noise|click|tone` — heurística de
  energia/espectro, declarada como tal na timeline.
- **Fala:** chunks `speech-like` (VAD por rótulo, gaps <0.7 s fundidos,
  teto 30 s/chunk) vão ao `deskdive-stt` local (faster-whisper,
  `127.0.0.1:20140`); o servidor aceita `response_format=verbose_json` e
  devolve segmentos com `start/end`, somados ao offset do chunk. Tom/
  música/ruído não vão ao STT (evita alucinação em tom puro). STT fora do
  ar ⇒ timeline sai com eventos e `warnings`, sem travar.
- **Captura tela/janela:** frames segmentados via `spectacle -b -n -f|-a`
  (KDE Wayland, silencioso) + áudio PipeWire/Pulse via `parec` (mic =
  fonte padrão; monitor = `<sink padrão>.monitor`; `both` mistura com
  `amix`). Teto 120 s a ≤2 fps.
- **Ring buffer:** daemon local grava segmentos de 5 s (frames 1 fps +
  `audio.wav`) em `~/.local/state/deskdive-perceive/ring/`, poda além da
  retenção (padrão 120 s, máx 600 s). `recent` monta a timeline da janela.

## Guardrails (privacidade/custo/tamanho)

- Ring **nunca** liga sem `--yes-i-want-recording`; sem a flag, recusa e
  nada é gravado. Ao ligar (fontes reais): notificação desktop +
  arquivo-indicador `~/.local/state/deskdive-perceive/RECORDING-ACTIVE`
  com instruções de parar/apagar. `watch wipe` só apaga dentro do state
  dir (checagem de path) e para o daemon antes.
- Nada sai da máquina: STT é loopback, frames/áudio ficam em disco local.
- Tetos: analyze ≤3600 s, ≤60 frames; capture ≤120 s/≤2 fps; retenção
  ≤600 s; frames ≤1280 px. Custo de contexto controlado pelo nº de frames
  (`--max-frames`, padrão 24) e pela contact sheet única.
- `--source synthetic` no watch existe só para provar o ring sem mic/tela
  (padrão de teste); não é fonte de percepção real.

## Prova (2026-12-30, frente percepcao-video-audio)

Vídeo gerado com verdade conhecida: 3 cenas (cores+textos), frases TTS
Piper pt-BR e tom 880 Hz em tempos declarados; pipeline respondeu cenas,
OCR, transcrição e evento de tom dentro das tolerâncias declaradas no
relatório da frente. Testes unitários: `tests/test_perceive.py`
(planejamento de frames, eventos, guardrails do ring).

## Resíduo conhecido

- Eventos sonoros são heurística (não classificador treinado):
  `music-like` vs `speech-like` pode confundir fala sobre música.
- Captura de janela = janela ativa do spectacle; janela nomeada arbitrária
  depende da frente mão/libei (ScreenShot2/portal) para seleção fina.
- STT `small` em CPU: latência cresce com a fala; chunks limitam o pior caso.
