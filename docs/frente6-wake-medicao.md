# Frente 6 — wake otimizada + medição (2026-12-26)

## O que mudou

1. **Snapshot de wake no meio da frase** (`src/models/speech/`): com wake
   ligada, após 900 ms de fala vozeada um snapshot do áudio até ali é
   transcrito em paralelo; o resultado entra como `Partial` e
   `WakeGate::hear_partial` abre o gate sem executar comando. Antes, o wake
   só era conhecido no `Final`, depois do fim da frase + silêncio + STT.
2. **Parcial estrito**: `hear_partial` aceita só nome exato (1 ou 2 tokens)
   ou saudação+nome — sem o fuzzy de nome inicial do `hear`. Motivo medido:
   snapshot truncado de "Escreve isso aqui" transcreve "Descreve isso
   aqui...", a distância de edição 2 de "deskdive" (FP). Near-miss espera
   o final fuzzy, como antes.
3. **Silêncio adaptativo**: fim de fala em 350 ms (em vez de 600) só se
   vozeado ≥400 ms, pico ≥8× piso de ruído e cauda quieta ≤1,5× piso;
   senão mantém `min_silence_ms`. `early_asr_ms` default 250→150.
4. **Server STT no repo** (`scripts/deskdive-stt-server.py`): `beam_size=1`
   (`STT_BEAM`), `condition_on_previous_text=False`, normalização de pico
   p/ 0,9 (ganho máx +18 dB) em áudio quieto, `vad_filter` ligado
   (sem ele, 1 s de silêncio alucina o prompt de wake: FP garantido).
   **Não implantado no residente** — trocar o `deskdive-stt.service` p/
   este script é passo de deploy separado.

Não entrou: rustpotter (sem crate em cache; download + enrollment + deps
~13 MB não cabiam com prova nesta frente — veredito prévio mantido: PoC
isolada atrás de flag é o próximo passo se o wake ainda doer), janela
wake separada com prompt curto (o snapshot já é essa janela; prompt do
server já é curto), VAD novo (o atual já é energia adaptativa: piso EMA
160–512, onset 3× piso, quiet <2× piso; pré-roll controlado 120 ms no
segmentador + 300 ms no SpeechOnset do diálogo).

## Bateria

`scripts/wake-battery.py`: Piper faber+cadu, 16 kHz, 300 ms de silêncio
inicial; simulação fiel do `VoiceGate`/`segments()` (bloco 20 ms, piso
EMA, early especulativo, commit) + STT real em porta separada
(20141 = cópia do residente beam5; 20142 = beam1; residente 20140
intocado). A/B intercalado por item. t0 = início da fala detectado;
t_wake = gate aceita; t_final = transcrição final disponível.
Positivas: 5 frases × 2 vozes × (0,9×/1,0× velocidade, −12 dB) = 30.
Negativas: 8 frases × 2 vozes = 16. FN extras: −18 dB e wake colado ×2 = 4.

**Load da máquina durante a bateria: 28–52 (6 cores, outras frentes
compilando).** Absolutos estão inflados (STT small levou mediana
3,2–4,2 s/item; em load ~11 a mesma frase levou 2,15 s via HTTP);
os deltas pareados por item são a leitura válida. Subconjunto limpo
re-rodado com load ~10 (5 frases × 2 vozes, 1,0×, 0 dB, server otimizado
já com normalização): t_wake mediana 3155→2241 ms, t_final 3155→2924 ms.

| positivas (n=30) | baseline | otimizado |
|---|---|---|
| t_wake mediana | 6325 ms | 4474 ms |
| t_wake p95 | 9414 ms | 6404 ms |
| t_final mediana | 6325 ms | 4786 ms |
| t_final p95 | 9414 ms | 7305 ms |
| ganho pareado t_wake | — | mediana 1587 ms, mais rápido 27/28 |
| ganho pareado t_final | — | mediana 1166 ms, mais rápido 29/30 |
| wake (FN) | 30/30 | 28/30 → 29/30 com normalização* |
| splits (commits>1) | 0/50 | 0/50 |

Snapshot disparou em 24/30 positivas e acordou nas 24 (frases curtas
"deskdive, para" e cadu −12 dB não atingem 900 ms vozeados).
FN extras: 4/4 nos dois. Negativas: FP 2/16 nos dois — "desk dive"
pausado transcreve "DeskDive" com/sem otimização (viés do prompt;
arguivelmente é o wake falado devagar). O FP extra do snapshot
("Descreve") foi eliminado pelo parcial estrito (reteste reproduziu o
snapshot e o gate estrito não acorda).

\* Os 2 FN do otimizado eram cadu −12 dB com beam1 perdendo a wake word;
a normalização de pico corrigiu 1 e o snapshot cobriu outro no reteste
(−12 dB: 9/10 wake de sistema). Resta 1 FN sintético: "deskdive, para"
cadu −12 dB, frase curta sem snapshot. Beam5 acerta esse caso; beam1 é
~0,55 s mais rápido que beam5 (probe: 3221→2668 ms frase cheia,
3077→2522 ms janela 1,2 s, mesmo texto). Troca explícita, `STT_BEAM`
reverte.

## Ponta a ponta

t_brain (1º token) já medido em 2026-12-25: 6,5–11,3 s — domina o total;
wake+STT otimizado é ~4,5 s sob load extremo, ~2,5–3 s em load normal
(estimativa do probe HTTP 2,15 s + snapshot durante a frase). TTS Piper primeiro byte (processo novo por frase, como no residente; load 42-45): faber mediana 3010 ms, cadu 2078 ms — também inflado por load, e spawn+load do modelo domina. Mesmo zerando o wake, a resposta
continua limitada por brain+STT; o ganho real aqui é o gate abrir
~1,6 s antes (HUD/grant/interrupção) e o final ~1,2 s antes.

## Riscos / limites

- Snapshot+early são 2 transcrições concorrentes no mesmo server STT;
  sob CPU disputada o final pode atrasar (medição sequencial não captura
  contenção). Mitigação futura: modelo tiny/base só p/ snapshot (não há
  em cache local) ou rustpotter.
- Áudio sintético Piper ≠ voz real/ruído de sala; FP/FN reais precisam de
  gravações do Rian. Negativa de ruído/teclado não rodada (gate de energia
  + VAD do server cobrem silêncio; teclado alto pode abrir segmento e
  gastar STT, mas wake exige texto).
- Merge com frente 4 (barge-in): toque em `dialogue.rs` é 1 hunk em
  `hear()`; `hear_partial` mora em `wake.rs`. Snapshot durante TTS: o
  capture já é suprimido enquanto toca (não-duplex), sem gate novo.
