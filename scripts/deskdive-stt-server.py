#!/usr/bin/env python3
"""Local faster-whisper STT for DeskDive (OpenAI-compatible transcriptions).

Frente-6 measured defaults (docs/frente6-wake-medicao.md):
- beam_size=1 (STT_BEAM): ~0.55 s faster than beam 5 on the wake battery
  phrases, identical transcripts. Greedy is enough for short commands.
- vad_filter stays ON: without it, 1 s of silence hallucinates the wake
  prompt ("DeskDive. Oi, DeskDive.") -- a false wake.
- condition_on_previous_text=False: each utterance is independent.
Env: STT_MODEL (small), STT_PORT (20140), STT_PROMPT, STT_BEAM (1).
Run: STT_PORT=20140 python3 scripts/deskdive-stt-server.py
"""
import os
from contextlib import asynccontextmanager

from fastapi import FastAPI, File, Form, UploadFile

MODEL = os.environ.get("STT_MODEL", "small")
PORT = int(os.environ.get("STT_PORT", "20140"))
# Bias Whisper toward the wake word; pt Whisper hears "deskdive" as "desculpe".
PROMPT = os.environ.get("STT_PROMPT", "DeskDive. Oi, DeskDive! Hey, DeskDive.")


@asynccontextmanager
async def lifespan(app: FastAPI):
    from faster_whisper import WhisperModel

    app.state.model = WhisperModel(MODEL, device="cpu", compute_type="int8")
    yield


app = FastAPI(lifespan=lifespan)


@app.get("/health")
def health() -> dict:
    return {"ok": True, "model": MODEL, "loaded": hasattr(app.state, "model")}


@app.post("/v1/audio/transcriptions")
def transcribe(
    file: UploadFile = File(...),
    model: str = Form("whisper-1"),
    language: str | None = Form(None),
    prompt: str | None = Form(None),
    response_format: str = Form("json"),
) -> dict:
    import io
    import wave

    import numpy as np

    data = file.file.read()
    with wave.open(io.BytesIO(data)) as wav:
        rate = wav.getframerate()
        channels = wav.getnchannels()
        width = wav.getsampwidth()
        raw = wav.readframes(wav.getnframes())
    if width == 2:
        samples = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    elif width == 1:
        samples = (np.frombuffer(raw, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    elif width == 4:
        samples = np.frombuffer(raw, dtype="<i4").astype(np.float32) / 2147483648.0
    else:
        return {"text": "", "error": f"unsupported sample width {width}"}
    if channels > 1:
        samples = samples.reshape(-1, channels).mean(axis=1)
    if rate != 16000:
        import soxr

        samples = soxr.resample(samples, rate, 16000, quality="HQ")
    # Peak-normalize quiet utterances (gain capped at +18 dB): greedy
    # decoding drops the wake word on low-level audio without it
    # (frente-6 battery, cadu at -12 dB). VAD still rejects silence.
    peak = float(abs(samples).max()) if samples.size else 0.0
    if 0.0 < peak < 0.9:
        samples = samples * min(8.0, 0.9 / peak)
    segments, info = app.state.model.transcribe(
        samples, language=language, vad_filter=True, initial_prompt=prompt or PROMPT, beam_size=int(os.environ.get("STT_BEAM","1")), condition_on_previous_text=False
    )
    seg_list = list(segments)
    text = "".join(seg.text for seg in seg_list).strip()
    if response_format == "verbose_json":
        # Perception timeline needs per-segment timestamps (additive:
        # plain json callers keep getting exactly {"text": ...}).
        return {
            "text": text,
            "language": getattr(info, "language", language),
            "duration": round(len(samples) / 16000.0, 3),
            "segments": [
                {"start": round(float(seg.start), 3),
                 "end": round(float(seg.end), 3),
                 "text": seg.text.strip()}
                for seg in seg_list
            ],
        }
    return {"text": text}


if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, host="127.0.0.1", port=PORT, log_level="warning")
