# CLI, TUI Console, MCP, and Local ACP Guide

DeskDive `v0.4.0` gives you three interchangeable ways to work: an interactive terminal console (`deskdive ui`), 18 scriptable CLI subcommands (all supporting `--json`), and native MCP / local ACP integrations.

## 1. Terminal console (`deskdive ui`)

Run `deskdive ui` in any terminal (works locally and over SSH):

- **First-run wizard** (when no `deskdive.toml` exists yet):
  1. Choose interface language (auto-selects from your system locale across 6 languages).
  2. Pick a model provider preset, select an auto-detected local ACP CLI tool, or skip for later.
  3. Choose execution mode (`Standard`, `Confirm all`, `Dry run`) and pacing.
- **Four console views** (switch with `1`–`4` or `Tab`, exit with `q`):
  - **`1 Live`**: Resident daemon status, `[s] Start daemon`, active route, execution defaults, and most recent run.
  - **`2 Models`**: Manage named providers, assign the 5 roles (`Brain`, `Decide`, `Motor`, `Verify`, `Speech`), set credentials, and test reachability. When a shared provider omits a provider-level `model`, the detail pane displays `Model override`.
  - **`3 Activity`**: Recent 7-day execution history (`u` opens usage and estimated cost).
  - **`4 System`**: Persistent preferences (language, desktop HUD style/anchor/skin, execution mode, pacing), memory browser (`g`), diagnostics (`h`), and session reset (`x`).

![DeskDive v0.4 terminal console Models view](../assets/deskdive-tui-models.png)

## 2. Full CLI reference (18 commands)

Every command accepts `--json` for scripting and agent callers, plus `--config <TOML>`, `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--skin`, and `--session <wayland|x11|hybrid>`.

| Group | Commands | Purpose |
| --- | --- | --- |
| **Console & interactive** | `deskdive ui`<br>`deskdive run [--prompt TEXT] [--text-only] [--headless] [--dev]` | Open the terminal console or start a direct voice/text session. |
| **Daemon & session** | `deskdive daemon start\|stop\|status\|run\|logs`<br>`deskdive session status\|pause\|resume\|stop\|reset` | Manage the single-writer background service and inspect or control the live session. |
| **Config & models** | `deskdive config show\|migrate`<br>`deskdive provider list\|add\|edit\|remove\|route\|test`<br>`deskdive credential list\|set\|remove` | Inspect/migrate `deskdive.toml`, wire named providers to roles, test reachability without leaking secrets, and store keys privately via stdin. |
| **Host integration & MCP** | `deskdive connect <claude-code\|codex\|opencode\|cursor>`<br>`deskdive disconnect <host>`<br>`deskdive mcp [--headless] [--print-config]` | Register/remove DeskDive cleanly in coding agent configs, or serve the 6 desktop tools over JSON-RPC stdio. |
| **Local ACP uplinks** | `deskdive uplink list\|prompt\|cancel` | List auto-detected local ACP CLI agents, send jobs, or cancel running work. |
| **Memory & diagnostics** | `deskdive memory list\|add\|forget\|edit\|reload`<br>`deskdive self-check`<br>`deskdive doctor [--all-routes] [--auth]` | Manage private persistent memory, test local capture/HUD/input monitoring, and check environment health. |
| **Records & benchmarks** | `deskdive usage [--days N]`<br>`deskdive history [--days N]`<br>`deskdive bench --output <DIR> [--gui]`<br>`deskdive register [--overwrite]` | Summarize token usage and cost, list recorded runs, benchmark capture/models, or register KWin Wayland desktop authorization. |

> **Note**: Changing and persisting UI/pacing preferences (`locale`, `hud_style`, `hud_anchor`, `skin`, `execution_mode`, `pacing`) is currently done in `deskdive ui` (`4 System`) or by editing `deskdive.toml`. CLI flags apply per invocation.

### Trace a standalone session

Run `deskdive run --text-only --dev` to follow the model in your terminal.
The trace goes to stderr. The usual reply still streams to stdout.
Match each action to its result by the command ID. A successful HTTP request
can still lead to a failed desktop action.

```text
[dev +12ms] request #1 model=example images=1 retry=false
[dev +890ms] HTTP 200 headers in 878ms
[dev +921ms] action c1 {"ready":{"text":"hello"}}
[dev +955ms] result c1 {"reason":"Text entry blocked (UnknownFocus)","status":"failed"}
```

Frame events show IDs and dimensions. HTTP traces show status and time to
response headers. They also show the model, image count and retry flag except
for Aggregate HTTP, which omits the request line. WebSocket traces show
normalized events without HTTP status or timing. Only the Responses API
can add public summaries.

DeskDive omits raw images, audio, headers and private reasoning.
It masks common credential patterns and limits each preview to 2,048 characters.
Prompts, action arguments and replies can still contain sensitive information.
Review terminal output before sharing it. DeskDive creates no extra trace file.

The flag traces the standalone Brain, which can use a local or remote provider.
If a resident daemon owns the session, stop it before starting a traced run.
Local shortcuts can skip the model entirely.

### Common CLI examples

```sh
# Check host readiness in JSON
deskdive doctor --json

# Add an OpenAI-compatible provider (explicit --model required) and route brain to it
deskdive provider add local_vllm --kind openai-compat --endpoint http://127.0.0.1:8000/v1 --model my-model
deskdive provider route brain local_vllm

# Add non-secret custom headers for gateways that require them
deskdive provider edit local_vllm --header x-session-id=deskdive --header x-title=DeskDive

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | deskdive credential set work

# Register DeskDive inside Claude Code without touching other settings
deskdive connect claude-code

# Preview v0.3 -> v0.4 config migration before applying
deskdive config migrate
```

## 3. What local ACP uplinks are (`deskdive uplink`)

**ACP (Agent Client Protocol)** lets DeskDive talk to local command-line agents over stdin/stdout JSON-RPC without asking you to configure a separate API key.

During first-run setup, DeskDive checks `PATH` for five supported local CLIs:
- `codex-acp`
- `claude-agent-acp`
- `qwen` (invoked with `--acp`)
- `gemini` (invoked with `--acp`)
- `qodercli` (invoked with `--acp`)

If any are found, DeskDive lists them dynamically under setup step 2 (machines without them do not see those entries). Choosing one adds an `[uplinks.<name>]` entry so you can dispatch jobs via `deskdive uplink prompt` while permission requests route through DeskDive's native desktop approval card.

## 4. MCP desktop tools (`deskdive mcp`)

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded screenshot and display geometry (`monitor_id`, `max_size` optional). |
| `desktop_act` | Submit one pointer/key/wait action, semantic update or `workflow` batch (`envelope` fences stale coordinates; risky clicks wait at `Confirm`). `return_observation` (alias `observe`) returns the post-action frame in the same reply. |
| `overlay_annotate` | Draw click-through highlights (`circle`, `box`, `arrow`, `label`) or clear with an empty list. |
| `session_status` | Read current state (`Active`, `Paused`, `Reviewing`, etc.) and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held inputs, and flush pending audio immediately. |

Pass `--headless` to keep desktop tools available without rendering the floating HUD pill.

### Guarded workflows (`workflow_v1`) and `return_observation`

`desktop_act` accepts exactly one of `action`, `update` or `workflow`. A workflow batches 1 to 12 steps (`move`, `click`, `scroll`, `type_text`, `press_key`, `wait`) into one call, so an 8-step sequence costs observe + one workflow call instead of observe + act/observe per step. Limits: at least one effect step, click count 1-3, scroll delta -20..20, text at most 256 characters in total, chord at most 8 keys, waits at most 1000 ms each and 2000 ms total, request at most 16384 bytes, and a 12 s deadline checked between steps. Steps run in order under the envelope pin with the usual per-step admission and review; the first error, review or deadline discards the remaining steps, and a review or dry-run plan also discards every image. Guide refuses workflows. `checkpoints` lists up to 3 strictly increasing 1-based step numbers before the final step: each returns a JPEG after that step and re-pins the remaining steps to that frame. `return_observation: true` (or capture options with `after_ms`) adds the final frame; at most 4 images travel in one reply. The initialize reply advertises `capabilities.experimental.workflow_v1` and `return_observation`. A workflow is an explicit client request, so `action_block_enabled` (which gates brain-proposed blocks) does not gate it.

```json
{"workflow":{"steps":[{"move":{"target":{"point":{"x":0.4,"y":0.6}}}},{"wait":{"ms":150}},{"scroll":{"target":{"point":{"x":0.4,"y":0.6}},"delta":-2}}],"checkpoints":[2]},"return_observation":true}
```

### Normalized capture regions

`desktop_observe` and the model `inspect` tool accept an optional normalized `region`:

```json
{"x":0.75,"y":0,"width":0.25,"height":0.1}
```

Coordinates are fractions `[0,1]` of the full selected monitor or virtual desktop, never pixels and never nested inside a previous crop. On mixed-DPI desktops this captures the requested area at native pixels before `max_size` scaling. Regions that overshoot the right or bottom edge are clamped; pixel-scale extents, negative origins, zero dimensions and malformed values are rejected. `region` cannot be combined with pixel `roi`; `roi` keeps full-source normalized action bounds while a `region` observation makes normalized `desktop_act` points relative to the crop. Subsequent model point actions use the crop until `inspect` without a region resets the full view.

## Canal de tools externo (Muse pensa, DeskDive faz) — 2026-12-30

O residente correto é daemon com IPC, sem kitty:
`deskdive --session hybrid daemon run` (unit user `deskdive.service` via
`~/.local/bin/deskdive-launch.sh`). Socket Unix local
`~/.config/deskdive/run/deskdive.sock` (0600). Um cliente externo chama as tools
de desktop direto e decide passo a passo — nada de digitar em kitty/HUD nem
mandar prompt pra outro cérebro:

```bash
deskdive --json session status
deskdive-tool observe /tmp/frame.jpg 1280 720
deskdive-tool act /tmp/after.jpg '{"click":{"target":{"point":{"x":0.25,"y":0.5}},"button":"left","count":1}}'
deskdive-tool act /tmp/after.jpg '{"drag":{"from":{"point":{"x":0.11,"y":0.6}},"to":{"point":{"x":0.33,"y":0.7}}}}'
deskdive-tool act /tmp/after.jpg '{"key":{"chord":["F2"]}}'
```

`scripts/deskdive-tool.py` (instalado em `~/.local/bin/deskdive-tool`) fala MCP
stdio com `deskdive mcp`, que anexa ao daemon via IPC; `act` usa envelope
implícito (sem observe prévio) e retorna meta + JPEG pós-ação com sha256.
Coordenadas são frações 0..1 da tela. Gate de review de clique, HUD, voz/STT/
Piper e cérebro muse-bridge seguem os mesmos. Movimento ambiente do mouse em
Ready/Listening não é takeover (o cliente decide entre observe e act);
clique/tecla físicos continuam takeover. `deskdive session prompt "..."`
existe como canal secundário de delegação, não é o loop principal.
Rollback: backup em `~/Documentos/mods/DeskDive-backups/integra_20261230_193118/`
(binário, launch, watchdog, units, config) — restaurar e
`systemctl --user daemon-reload && systemctl --user restart deskdive.service`.

## Semantic eye/hand: `deskdive a11y` (AT-SPI2, fase 1 computer use)

Muse pensa e decide passo a passo; o DeskDive executa e reporta. Além do
canal observe/act por coordenada, o subcomando `a11y` (Linux, feature
`a11y`, zbus direto no barramento AT-SPI2) observa a árvore semântica e
age pelo toolkit (`Action.DoAction`), sem coordenada:

```bash
deskdive --json a11y apps
deskdive --json a11y find 'Relógio digital' --app plasmashell
deskdive --json a11y act 'Relógio digital' --app plasmashell [--dry-run] [--index N]
deskdive --json a11y marks --app plasmashell --out /tmp/marks.png --ocr
deskdive --json a11y windows   # geometria KWin via scripting, read-only
deskdive-tool find 'Volume' --app plasmashell
deskdive-tool act-a11y 'Volume do áudio' --app plasmashell
deskdive-tool marks /tmp/marks.png --app plasmashell --ocr
```

Snapshot limitado (4000 nós, profundidade 14, `truncated` explícito),
ambiguidade recusada sem `--index`, ações revalidadas antes do DoAction,
sem replay de ação ambígua. Browsers ficam fora da árvore salvo `--app`
explícito (conteúdo de página não vaza por padrão). Set-of-marks numera
elementos visíveis (AT-SPI `showing` + OCR tesseract + template por
correlação) sobre screenshot silencioso (spectacle); cada mark traz
bounds medidos e ponto 0..1 compatível com `desktop_act`. Design
informado por agent-sh/computer-use-linux (MIT); implementação própria.

## Percepção vídeo+áudio: `deskdive-tool perceive|watch|recent`

Timeline fundida (keyframes de cena + amostragem adaptativa como imagens
reais, OCR, transcrição local com timestamps, eventos sonoros) e ring
buffer "o que acabou de acontecer" só com ativação explícita
(`--yes-i-want-recording`, retenção curta, indicador + notificação,
`watch wipe` apaga). Detalhe, guardrails e prova:
`docs/percepcao-video-audio.md`.

```bash
deskdive-tool perceive analyze ~/Videos/clipe.mp4
deskdive-tool perceive capture --source screen --duration 15 --audio monitor
deskdive-tool watch start --source screen --audio monitor --yes-i-want-recording
deskdive-tool recent --seconds 60
deskdive-tool watch stop && deskdive-tool watch wipe
```
