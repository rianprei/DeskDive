#!/usr/bin/env python3
"""DeskDive perception: fused video + audio timeline for Muse.

Muse thinks; DeskDive is the body. This module gives the body eyes+ears
over time: scene-change keyframes + adaptive sampling (real image files
Muse can look at), OCR per frame, local transcription with timestamps
(deskdive-stt / faster-whisper on loopback), and basic sound events
(silence / speech-like / music-like / noise / click / tone) from energy
and spectrum heuristics. Everything is local; nothing is uploaded.

This is functional perception (frames + transcript + events), NOT a
native video/audio modality of the model.

Commands (also exposed as `deskdive-tool perceive|watch|recent|...`):
  analyze <video> [--out DIR] [--max-frames N] [--lang pt] [--no-ocr]
                  [--no-stt] [--scene-threshold 0.35]
  capture --source screen|window --duration S [--fps 1]
          [--audio mic|monitor|both|none] [--out DIR] [--dry-run]
  watch start --source screen|window|synthetic --retention S
              --audio mic|monitor|both|none --yes-i-want-recording
  watch stop|status|wipe
  recent [--seconds 60] [--out DIR]     # "what just happened"

Guardrails:
  - watch (ring buffer) NEVER starts without --yes-i-want-recording,
    keeps only --retention seconds (default 120, max 600), writes an
    ACTIVE indicator file + desktop notification (real sources), and
    `watch wipe` deletes everything it recorded.
  - caps: analyze duration <= 3600 s, frames <= 60, capture <= 120 s
    at <= 2 fps, frames downscaled to <= 1280 px wide.
  - STT is loopback-only (127.0.0.1:20140); frames/audio stay on disk
    under the chosen --out / state dir.
"""
import argparse
import hashlib
import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import time
import urllib.request
import uuid
import wave

VERSION = 1
STT_URL = os.environ.get("DESKDIVE_STT_URL", "http://127.0.0.1:20140/v1/audio/transcriptions")
STATE_DIR = os.path.expanduser(os.environ.get(
    "DESKDIVE_PERCEIVE_STATE", "~/.local/state/deskdive-perceive"))
MAX_ANALYZE_S = 3600
MAX_FRAMES = 60
MAX_CAPTURE_S = 120
MAX_RETENTION_S = 600


def run(cmd, timeout=120, check=True):
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if check and proc.returncode != 0:
        raise RuntimeError(f"{cmd[0]} failed ({proc.returncode}): {proc.stderr[-500:]}")
    return proc


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------- video

def probe(path):
    out = run(["ffprobe", "-v", "quiet", "-print_format", "json",
               "-show_format", "-show_streams", path]).stdout
    info = json.loads(out)
    streams = info.get("streams", [])
    video = next((s for s in streams if s.get("codec_type") == "video"), None)
    audio = next((s for s in streams if s.get("codec_type") == "audio"), None)
    duration = float(info.get("format", {}).get("duration") or 0)
    if not duration and video:
        duration = float(video.get("duration") or 0)
    return {"duration_s": round(duration, 3),
            "has_video": video is not None, "has_audio": audio is not None,
            "width": video.get("width") if video else None,
            "height": video.get("height") if video else None,
            "video_codec": video.get("codec_name") if video else None,
            "audio_codec": audio.get("codec_name") if audio else None}


def scene_times(path, threshold=0.35):
    """Scene-change timestamps via ffmpeg scene score (no decoding to disk)."""
    proc = run(["ffmpeg", "-hide_banner", "-i", path,
                "-vf", f"select='gt(scene,{threshold})',showinfo",
                "-f", "null", "-"], timeout=600, check=False)
    times = [float(m) for m in re.findall(r"pts_time:([0-9.]+)", proc.stderr)]
    return sorted({round(t, 3) for t in times if t > 0.05})


def plan_frame_times(duration, scenes, max_frames=24):
    """Adaptive sampling: scene keyframes first, uniform fill, dedup, cap.

    Interval adapts to duration so short clips are dense and long ones
    stay within the frame/cost cap. Returns [(t, is_scene), ...].
    """
    max_frames = max(1, min(max_frames, MAX_FRAMES))
    if duration <= 0:
        return [(0.0, False)]
    picked = {round(min(s + 0.05, max(duration - 0.05, 0)), 3): True
              for s in scenes}
    interval = max(0.5 if duration < 8 else 1.0, duration / max_frames)
    t = min(0.1, duration / 2)
    while t < duration:
        picked.setdefault(round(t, 3), False)
        t += interval
    picked.setdefault(round(max(duration - 0.1, 0), 3), False)
    items = sorted(picked.items())
    deduped = []
    for t, is_scene in items:
        if deduped and t - deduped[-1][0] < 0.35:
            if is_scene and not deduped[-1][1]:
                deduped[-1] = (t, True)
            continue
        deduped.append((t, is_scene))
    while len(deduped) > max_frames:
        uniform = [i for i, (_, s) in enumerate(deduped) if not s]
        if uniform:
            del deduped[uniform[len(uniform) // 2]]
        else:
            del deduped[len(deduped) // 2]
    return deduped


def extract_frame(path, t, out_path, max_w=1280):
    run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-ss", f"{t:.3f}",
         "-i", path, "-frames:v", "1",
         "-vf", f"scale='min({max_w},iw)':-2", "-q:v", "3", "-y", out_path],
        timeout=60)


def ocr_frame(path, langs="por+eng"):
    if not shutil.which("tesseract"):
        return None
    proc = run(["tesseract", path, "stdout", "--psm", "11", "-l", langs],
               timeout=60, check=False)
    if proc.returncode != 0:
        return None
    text = re.sub(r"\n{3,}", "\n\n", proc.stdout).strip()
    if text:
        return text
    # Fallback: light text on saturated color (white on red) has weak
    # luminance contrast; retry inverted grayscale.
    try:
        from PIL import Image, ImageOps
        tmp = path + ".ocr-inv.png"
        ImageOps.invert(Image.open(path).convert("RGB")).convert("L").save(tmp)
        proc = run(["tesseract", tmp, "stdout", "--psm", "11", "-l", langs],
                   timeout=60, check=False)
        os.unlink(tmp)
        if proc.returncode == 0:
            return re.sub(r"\n{3,}", "\n\n", proc.stdout).strip()
    except Exception:
        pass
    return ""


def ocr_frames(frames, do_ocr=True):
    """OCR in parallel, deduped by frame sha256 (static scenes repeat)."""
    if not do_ocr:
        for fr in frames:
            fr["ocr"] = None
        return frames
    unique = {}
    for fr in frames:
        unique.setdefault(fr["sha256"], fr["path"])
    results = {}
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=4) as pool:
        for sha, text in zip(unique, pool.map(ocr_frame, unique.values())):
            results[sha] = text
    for fr in frames:
        fr["ocr"] = results.get(fr["sha256"])
    return frames


def contact_sheet(frames, out_path, cols=4, thumb_w=320):
    """Grid of keyframes with timestamp labels; one image Muse can scan."""
    try:
        from PIL import Image, ImageDraw
    except ImportError:
        return None
    if not frames:
        return None
    thumbs = []
    for fr in frames:
        img = Image.open(fr["path"]).convert("RGB")
        ratio = thumb_w / img.width
        img = img.resize((thumb_w, max(1, int(img.height * ratio))))
        label_h = 22
        cell = Image.new("RGB", (thumb_w, img.height + label_h), (20, 20, 20))
        cell.paste(img, (0, label_h))
        draw = ImageDraw.Draw(cell)
        tag = f"t={fr['t']:.2f}s" + (" SCENE" if fr.get("scene_change") else "")
        draw.text((6, 4), tag, fill=(255, 220, 80))
        thumbs.append(cell)
    rows = math.ceil(len(thumbs) / cols)
    cell_h = max(t.height for t in thumbs)
    sheet = Image.new("RGB", (cols * thumb_w, rows * cell_h), (20, 20, 20))
    for i, thumb in enumerate(thumbs):
        sheet.paste(thumb, ((i % cols) * thumb_w, (i // cols) * cell_h))
    sheet.save(out_path, quality=85)
    return out_path

# ---------------------------------------------------------------- audio

def extract_audio(path, out_wav):
    run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-i", path,
         "-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le",
         "-y", out_wav], timeout=300)


def read_wav_mono(path):
    with wave.open(path, "rb") as wav:
        rate, channels, width = wav.getframerate(), wav.getnchannels(), wav.getsampwidth()
        raw = wav.readframes(wav.getnframes())
    if width != 2:
        raise RuntimeError(f"expected 16-bit wav, got width={width}")
    import array
    samples = array.array("h")
    samples.frombytes(raw[: len(raw) - (len(raw) % 2)])
    if channels > 1:
        samples = array.array("h", [int(sum(samples[i:i + channels]) / channels)
                                     for i in range(0, len(samples) - channels + 1, channels)])
    return rate, [s / 32768.0 for s in samples]


BANDS = [100, 200, 300, 500, 800, 1200, 2000, 3000, 4500, 6500]


def _goertzel(samples, rate, freq):
    n = len(samples)
    if n == 0:
        return 0.0
    k = 2 * math.pi * freq / rate
    coeff = 2 * math.cos(k)
    s0 = s1 = s2 = 0.0
    for x in samples:
        s0 = x + coeff * s1 - s2
        s2, s1 = s1, s0
    power = s1 * s1 + s2 * s2 - coeff * s1 * s2
    return max(power, 0.0) / (n * n)


def window_features(rate, samples, hop_s=0.1, win_s=0.128):
    """Per-hop RMS/ZCR/spectral features. Numpy FFT when available
    (long files), stdlib Goertzel fallback (identical band energies)."""
    try:
        import numpy as np
    except ImportError:
        np = None
    if np is not None:
        hop = max(1, int(rate * hop_s))
        win = max(64, int(rate * win_s))
        arr = np.asarray(samples, dtype=np.float64)
        feats = []
        edges = [0] + [int(math.sqrt(a * b) * win / rate)
                       for a, b in zip(BANDS, BANDS[1:])] + [win // 2]
        for start in range(0, max(len(arr) - win + 1, 1), hop):
            seg = arr[start:start + win]
            if len(seg) < 64:
                break
            rms = float(np.sqrt(np.mean(seg * seg)))
            zcr = float(np.mean((seg[:-1] < 0) != (seg[1:] < 0)))
            spectrum = np.abs(np.fft.rfft(seg * np.hanning(len(seg)))) ** 2
            band_e = [float(spectrum[lo:hi].sum())
                      for lo, hi in zip(edges, edges[1:])]
            total = sum(band_e) or 1e-12
            feats.append({
                "t": start / rate, "rms_db": 20 * math.log10(rms + 1e-9),
                "zcr": zcr,
                "centroid_hz": sum(f * e for f, e in zip(BANDS, band_e)) / total,
                "tonality": max(band_e) / total})
        return feats
    hop = max(1, int(rate * hop_s))
    win = max(64, int(rate * win_s))
    feats = []
    for start in range(0, max(len(samples) - win + 1, 1), hop):
        seg = samples[start:start + win]
        if len(seg) < 64:
            break
        rms = math.sqrt(sum(x * x for x in seg) / len(seg))
        zcr = sum(1 for a, b in zip(seg, seg[1:]) if (a < 0) != (b < 0)) / len(seg)
        band_e = [_goertzel(seg, rate, f) for f in BANDS]
        total = sum(band_e) or 1e-12
        centroid = sum(f * e for f, e in zip(BANDS, band_e)) / total
        tonality = max(band_e) / total
        feats.append({"t": start / rate, "rms_db": 20 * math.log10(rms + 1e-9),
                      "zcr": zcr, "centroid_hz": centroid, "tonality": tonality})
    return feats


def classify_window(f, noise_floor_db):
    # Cap the adaptive threshold: in a clip with no silence the floor
    # estimate is the signal itself and must not swallow it.
    if f["rms_db"] < min(max(-48.0, noise_floor_db + 6), -36.0):
        return "silence"
    if f["tonality"] > 0.75 and f["zcr"] < 0.2:
        return "tone"
    if f["zcr"] > 0.32 and f["centroid_hz"] > 3500:
        return "noise"
    if 250 <= f["centroid_hz"] <= 3500 and 0.015 <= f["zcr"] <= 0.30:
        return "speech-like"
    if f["tonality"] > 0.30:
        return "music-like"
    return "noise"


def audio_events(rate, samples):
    """Merge classified windows into events; clicks are short loud bursts."""
    feats = window_features(rate, samples)
    if not feats:
        return [], []
    levels = sorted(f["rms_db"] for f in feats)
    noise_floor = levels[max(0, int(len(levels) * 0.2) - 1)]
    labels = [classify_window(f, noise_floor) for f in feats]
    i = 0
    while i < len(labels):
        if labels[i] == "silence":
            i += 1
            continue
        j = i
        while j < len(labels) and labels[j] != "silence":
            j += 1
        if (j - i) * 0.1 <= 0.25:
            for k in range(i, j):
                labels[k] = "click"
        i = j
    clicks = [i for i, label in enumerate(labels) if label == "click"]
    smoothed = []
    for i in range(len(labels)):
        window = labels[max(0, i - 2):i + 3]
        smoothed.append(max(set(window), key=window.count))
    labels = smoothed
    for i in clicks:
        labels[i] = "click"
    events = []
    for f, label in zip(feats, labels):
        if events and events[-1]["kind"] == label and f["t"] - events[-1]["end"] < 0.25:
            ev = events[-1]
            ev["end"] = round(f["t"] + 0.1, 3)
            ev["_rms"].append(f["rms_db"])
            ev["_cent"].append(f["centroid_hz"])
        else:
            events.append({"kind": label, "start": round(f["t"], 3),
                           "end": round(f["t"] + 0.1, 3),
                           "_rms": [f["rms_db"]], "_cent": [f["centroid_hz"]]})
    for ev in events:
        ev["mean_rms_db"] = round(sum(ev["_rms"]) / len(ev["_rms"]), 1)
        ev["mean_centroid_hz"] = round(sum(ev["_cent"]) / len(ev["_cent"]))
        del ev["_rms"], ev["_cent"]
    chunks = []
    for ev in events:
        if ev["kind"] != "speech-like":
            continue
        if chunks and ev["start"] - chunks[-1][1] < 0.7:
            chunks[-1][1] = ev["end"]
        else:
            chunks.append([ev["start"], ev["end"]])
    chunks = [[max(0.0, s - 0.15), e + 0.15] for s, e in chunks if e - s >= 0.25]
    return events, chunks


def slice_wav(rate, samples, start, end, out_path):
    seg = samples[int(start * rate):int(end * rate)]
    import array
    pcm = array.array("h", [max(-32768, min(32767, int(x * 32767))) for x in seg])
    with wave.open(out_path, "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(rate)
        wav.writeframes(pcm.tobytes())


def transcribe_chunk(wav_path, offset_s, lang):
    """POST one chunk to local deskdive-stt; segments carry timestamps."""
    boundary = "----deskdive" + uuid.uuid4().hex
    with open(wav_path, "rb") as f:
        data = f.read()
    parts = []
    for name, value in [("model", "whisper-1"), ("response_format", "verbose_json"),
                        ("language", lang or ""), ("prompt", "")]:
        if value == "" and name in ("language",):
            continue
        parts.append(f"--{boundary}\r\nContent-Disposition: form-data; "
                     f'name="{name}"\r\n\r\n{value}\r\n'.encode())
    parts.append(f"--{boundary}\r\nContent-Disposition: form-data; "
                 f'name="file"; filename="chunk.wav"\r\n'
                 f"Content-Type: audio/wav\r\n\r\n".encode() + data + b"\r\n")
    parts.append(f"--{boundary}--\r\n".encode())
    req = urllib.request.Request(
        STT_URL, data=b"".join(parts), method="POST",
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
    with urllib.request.urlopen(req, timeout=180) as resp:
        payload = json.loads(resp.read().decode("utf-8", "replace"))
    segments = payload.get("segments") or []
    if segments:
        return [{"start": round(offset_s + float(s.get("start", 0)), 3),
                 "end": round(offset_s + float(s.get("end", 0)), 3),
                 "text": (s.get("text") or "").strip()}
                for s in segments if (s.get("text") or "").strip()]
    text = (payload.get("text") or "").strip()
    return [{"start": round(offset_s, 3), "end": None, "text": text}] if text else []


def transcribe(rate, samples, chunks, lang, tmp_dir, warnings):
    out = []
    for i, (start, end) in enumerate(chunks):
        pieces = [(s, min(s + 30.0, end)) for s in
                  [start + 30.0 * k for k in range(int((end - start) // 30) + 1)]
                  if s < end]
        for j, (s, e) in enumerate(pieces):
            wav_path = os.path.join(tmp_dir, f"chunk_{i}_{j}.wav")
            slice_wav(rate, samples, s, e, wav_path)
            try:
                segs = transcribe_chunk(wav_path, s, lang)
                for seg in segs:
                    if seg["end"] is None:
                        seg["end"] = round(e, 3)
                out.extend(segs)
            except Exception as exc:
                warnings.append(f"stt unavailable for chunk @{s:.1f}s: {exc}")
                return out
    return sorted(out, key=lambda s: s["start"])


# ---------------------------------------------------------------- timeline

def build_timeline(source, frames, scenes, transcript, events, warnings, started):
    return {
        "version": VERSION,
        "kind": "deskdive-perception-timeline",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "source": source,
        "scenes_s": scenes,
        "frames": frames,
        "transcript": transcript,
        "audio_events": events,
        "warnings": warnings,
        "latency_s": round(time.time() - started, 3),
        "guardrails": {"local_only": True, "stt_loopback_only": True,
                       "max_frames": MAX_FRAMES, "frame_max_width": 1280},
        "honesty": "functional perception: keyframe images + OCR + local "
                   "transcription + sound-event heuristics; not a native "
                   "video/audio modality of the model",
    }


def analyze_audio_wav(wav_path, out_dir, lang, do_stt, warnings):
    rate, samples = read_wav_mono(wav_path)
    events, chunks = audio_events(rate, samples)
    transcript = []
    if do_stt and chunks:
        transcript = transcribe(rate, samples, chunks, lang, out_dir, warnings)
    elif do_stt:
        warnings.append("no speech-like chunks detected; nothing transcribed")
    return events, transcript


def analyze_file(path, out_dir, max_frames=24, lang="pt", do_ocr=True,
                 do_stt=True, scene_threshold=0.35):
    started = time.time()
    warnings = []
    os.makedirs(out_dir, exist_ok=True)
    meta = probe(path)
    if meta["duration_s"] > MAX_ANALYZE_S:
        raise SystemExit(f"refusing: duration {meta['duration_s']}s > cap {MAX_ANALYZE_S}s")
    scenes, frames = [], []
    if meta["has_video"]:
        scenes = scene_times(path, scene_threshold)
        for i, (t, is_scene) in enumerate(
                plan_frame_times(meta["duration_s"], scenes, max_frames)):
            frame_path = os.path.join(out_dir, f"frame_{i:02d}_t{t:08.3f}.jpg")
            extract_frame(path, t, frame_path)
            frames.append({"t": t, "path": os.path.abspath(frame_path),
                           "bytes": os.path.getsize(frame_path),
                           "sha256": sha256_file(frame_path),
                           "scene_change": is_scene,
                           "ocr": None})
    else:
        warnings.append("no video stream")
    ocr_frames(frames, do_ocr)
    events, transcript = [], []
    if meta["has_audio"]:
        wav_path = os.path.join(out_dir, "audio_16k.wav")
        extract_audio(path, wav_path)
        events, transcript = analyze_audio_wav(wav_path, out_dir, lang, do_stt, warnings)
    else:
        warnings.append("no audio stream")
    sheet = contact_sheet(frames, os.path.join(out_dir, "contact_sheet.jpg"))
    source = {"kind": "file", "path": os.path.abspath(path), **meta}
    timeline = build_timeline(source, frames, scenes, transcript, events,
                              warnings, started)
    timeline["contact_sheet"] = os.path.abspath(sheet) if sheet else None
    return write_timeline(timeline, out_dir)


def analyze_frames(frames_in, wav_path, out_dir, lang, do_stt, do_ocr, source):
    """Timeline from pre-captured frames [(t, path)] + optional wav."""
    started = time.time()
    warnings = []
    os.makedirs(out_dir, exist_ok=True)
    frames = []
    for i, (t, src) in enumerate(sorted(frames_in)):
        dst = os.path.join(out_dir, f"frame_{i:02d}_t{t:08.3f}.jpg")
        if os.path.abspath(src) != os.path.abspath(dst):
            shutil.copyfile(src, dst)
        frames.append({"t": round(t, 3), "path": os.path.abspath(dst),
                       "bytes": os.path.getsize(dst), "sha256": sha256_file(dst),
                       "scene_change": False,
                       "ocr": None})
    ocr_frames(frames, do_ocr)
    events, transcript = [], []
    if wav_path and os.path.exists(wav_path):
        events, transcript = analyze_audio_wav(wav_path, out_dir, lang, do_stt, warnings)
    sheet = contact_sheet(frames, os.path.join(out_dir, "contact_sheet.jpg"))
    timeline = build_timeline(source, frames, [], transcript, events,
                              warnings, started)
    timeline["contact_sheet"] = os.path.abspath(sheet) if sheet else None
    return write_timeline(timeline, out_dir)


def write_timeline(timeline, out_dir):
    path = os.path.join(out_dir, "timeline.json")
    with open(path, "w", encoding="utf-8") as f:
        json.dump(timeline, f, ensure_ascii=False, indent=1)
    timeline["timeline_path"] = os.path.abspath(path)
    return timeline


def summarize(timeline):
    return {"timeline_path": timeline["timeline_path"],
            "contact_sheet": timeline.get("contact_sheet"),
            "duration_s": timeline["source"].get("duration_s"),
            "scenes_s": timeline["scenes_s"],
            "frames": [{"t": f["t"], "path": f["path"], "ocr": f["ocr"]}
                       for f in timeline["frames"]],
            "transcript": timeline["transcript"],
            "audio_events": [e for e in timeline["audio_events"]
                             if e["kind"] != "silence"],
            "warnings": timeline["warnings"],
            "latency_s": timeline["latency_s"]}


# ---------------------------------------------------------------- capture

def default_sink_monitor():
    sink = run(["pactl", "get-default-sink"], check=False).stdout.strip()
    return f"{sink}.monitor" if sink else None


def audio_device(kind):
    if kind == "mic":
        return run(["pactl", "get-default-source"], check=False).stdout.strip() or None
    if kind == "monitor":
        return default_sink_monitor()
    return None


def start_audio_capture(kind, raw_path):
    """parec (PipeWire/Pulse) raw s16le 16k mono; returns list or None."""
    if kind == "none":
        return None
    devices = []
    if kind in ("mic", "both"):
        devices.append(("mic", audio_device("mic")))
    if kind in ("monitor", "both"):
        devices.append(("monitor", audio_device("monitor")))
    procs = []
    for name, device in devices:
        if not device:
            continue
        out = open(f"{raw_path}.{name}", "wb")
        procs.append((name, subprocess.Popen(
            ["parec", f"--device={device}", "--format=s16le", "--rate=16000",
             "--channels=1"], stdout=out, stderr=subprocess.DEVNULL)))
    return procs


def stop_audio_capture(procs, raw_path, wav_path):
    if not procs:
        return None
    for _, proc in procs:
        proc.terminate()
    for _, proc in procs:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    raws = [f"{raw_path}.{name}" for name, _ in procs
            if os.path.exists(f"{raw_path}.{name}")]
    if not raws:
        return None
    if len(raws) == 1:
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "s16le",
               "-ar", "16000", "-ac", "1", "-i", raws[0], "-y", wav_path]
    else:
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error"]
        for raw in raws:
            cmd += ["-f", "s16le", "-ar", "16000", "-ac", "1", "-i", raw]
        cmd += ["-filter_complex", f"amix=inputs={len(raws)}:duration=longest",
                "-y", wav_path]
    run(cmd, timeout=60, check=False)
    return wav_path if os.path.exists(wav_path) else None


def grab_frame(source, out_jpg):
    """One screen/window frame via spectacle (KDE Wayland), downscaled."""
    tmp_png = out_jpg + ".png"
    flag = "-a" if source == "window" else "-f"
    run(["spectacle", "-b", "-n", flag, "-o", tmp_png], timeout=30)
    run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-i", tmp_png,
         "-vf", "scale='min(1280,iw)':-2", "-q:v", "3", "-y", out_jpg], timeout=30)
    os.unlink(tmp_png)


def capture(source, duration, fps, audio, out_dir, lang, do_stt=True):
    if duration > MAX_CAPTURE_S:
        raise SystemExit(f"refusing: capture {duration}s > cap {MAX_CAPTURE_S}s")
    fps = min(fps, 2.0)
    os.makedirs(out_dir, exist_ok=True)
    raw_path = os.path.join(out_dir, "capture.raw")
    procs = start_audio_capture(audio, raw_path)
    frames, started = [], time.time()
    try:
        while True:
            t = time.time() - started
            if t >= duration:
                break
            frame_path = os.path.join(out_dir, f"cap_t{t:08.3f}.jpg")
            grab_frame(source, frame_path)
            frames.append((round(t, 3), frame_path))
            wait = (len(frames) / fps) - (time.time() - started)
            if wait > 0:
                time.sleep(wait)
    finally:
        wav_path = stop_audio_capture(procs, raw_path,
                                      os.path.join(out_dir, "audio_16k.wav"))
    return analyze_frames(frames, wav_path, out_dir, lang, do_stt, True,
                          {"kind": f"capture-{source}", "duration_s": duration,
                           "audio": audio, "fps": fps})


# ---------------------------------------------------------------- ring buffer

def ring_dir():
    return os.path.join(STATE_DIR, "ring")


def watch_state_path():
    return os.path.join(STATE_DIR, "watch.json")


def watch_status():
    try:
        with open(watch_state_path(), encoding="utf-8") as f:
            state = json.load(f)
    except (OSError, ValueError):
        return {"active": False}
    alive = False
    try:
        os.kill(state["pid"], 0)
        alive = True
    except (OSError, KeyError):
        pass
    state["active"] = alive
    state["indicator"] = os.path.join(STATE_DIR, "RECORDING-ACTIVE")
    return state


def prune_ring(retention_s):
    cutoff = time.time() - retention_s
    base = ring_dir()
    if not os.path.isdir(base):
        return
    for name in os.listdir(base):
        path = os.path.join(base, name)
        try:
            stamp = int(name.split("_")[1]) / 1000.0
        except (IndexError, ValueError):
            continue
        if stamp < cutoff:
            shutil.rmtree(path, ignore_errors=True)


def synthetic_segment(seg_dir, segment_s, index):
    """Test-pattern segment: proves the ring without mic/screen."""
    os.makedirs(seg_dir, exist_ok=True)
    colors = ["red", "green", "blue", "yellow"]
    color = colors[index % len(colors)]
    for i in range(int(segment_s)):
        run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "lavfi",
             "-i", f"color={color}:size=640x360", "-frames:v", "1",
             "-y", os.path.join(seg_dir, f"frame_{i:02d}.jpg")], timeout=30)
    run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "lavfi",
         "-i", f"sine=frequency={440 + 110 * index}:duration={segment_s}",
         "-ac", "1", "-ar", "16000", "-y",
         os.path.join(seg_dir, "audio.wav")], timeout=30)


def real_segment(seg_dir, source, audio, segment_s):
    os.makedirs(seg_dir, exist_ok=True)
    raw_path = os.path.join(seg_dir, "seg.raw")
    procs = start_audio_capture(audio, raw_path)
    started = time.time()
    try:
        i = 0
        while time.time() - started < segment_s:
            grab_frame(source, os.path.join(seg_dir, f"frame_{i:02d}.jpg"))
            i += 1
            wait = started + i - time.time()
            if wait > 0:
                time.sleep(wait)
    finally:
        stop_audio_capture(procs, raw_path, os.path.join(seg_dir, "audio.wav"))


def watch_daemon(source, audio, retention_s, segment_s=5):
    os.makedirs(ring_dir(), exist_ok=True)
    indicator = os.path.join(STATE_DIR, "RECORDING-ACTIVE")
    with open(indicator, "w", encoding="utf-8") as f:
        f.write(f"deskdive perception recording ACTIVE since "
                f"{time.strftime('%Y-%m-%dT%H:%M:%S%z')} source={source} "
                f"audio={audio} retention={retention_s}s "
                f"stop: deskdive-tool watch stop ; erase: deskdive-tool watch wipe\n")
    if source != "synthetic" and shutil.which("notify-send"):
        subprocess.run(["notify-send", "DeskDive percepção ATIVA",
                        f"gravando {source}+{audio}, retenção {retention_s}s. "
                        "Parar: deskdive-tool watch stop"],
                       check=False, timeout=10)
    index = 0
    try:
        while True:
            seg_dir = os.path.join(ring_dir(), f"seg_{int(time.time() * 1000)}")
            if source == "synthetic":
                synthetic_segment(seg_dir, segment_s, index)
                time.sleep(segment_s)
            else:
                real_segment(seg_dir, source, audio, segment_s)
            index += 1
            prune_ring(retention_s)
    finally:
        try:
            os.unlink(indicator)
        except OSError:
            pass


def watch_start(source, audio, retention_s, confirmed):
    if not confirmed:
        raise SystemExit(
            "refusing: ring buffer records screen/mic continuously. "
            "Re-run with --yes-i-want-recording to activate explicitly. "
            "Nothing was recorded.")
    retention_s = max(15, min(retention_s, MAX_RETENTION_S))
    status = watch_status()
    if status.get("active"):
        raise SystemExit(f"already active: {json.dumps(status)}")
    os.makedirs(STATE_DIR, exist_ok=True)
    log = open(os.path.join(STATE_DIR, "watch.log"), "ab")
    proc = subprocess.Popen(
        [sys.executable, os.path.abspath(__file__), "_watch-daemon",
         "--source", source, "--audio", audio,
         "--retention", str(retention_s)],
        stdout=log, stderr=log, start_new_session=True)
    state = {"pid": proc.pid, "source": source, "audio": audio,
             "retention_s": retention_s,
             "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
             "ring_dir": ring_dir()}
    with open(watch_state_path(), "w", encoding="utf-8") as f:
        json.dump(state, f)
    return {**state, "active": True,
            "indicator": os.path.join(STATE_DIR, "RECORDING-ACTIVE"),
            "stop": "deskdive-tool watch stop", "wipe": "deskdive-tool watch wipe"}


def watch_stop():
    status = watch_status()
    if status.get("active"):
        try:
            os.killpg(os.getpgid(status["pid"]), signal.SIGTERM)
        except OSError:
            try:
                os.kill(status["pid"], signal.SIGTERM)
            except OSError:
                pass
        time.sleep(0.5)
    for path in (watch_state_path(), os.path.join(STATE_DIR, "RECORDING-ACTIVE")):
        try:
            os.unlink(path)
        except OSError:
            pass
    return {"active": False, "was": status}


def watch_wipe():
    watch_stop()
    base = os.path.realpath(ring_dir())
    state_root = os.path.realpath(STATE_DIR)
    if not base.startswith(state_root + os.sep):
        raise SystemExit(f"refusing wipe outside state dir: {base}")
    shutil.rmtree(base, ignore_errors=True)
    return {"wiped": base, "active": False}


def recent(seconds, out_dir, lang, do_stt=True):
    """'What just happened': timeline from the last N s of the ring."""
    base = ring_dir()
    if not os.path.isdir(base):
        raise SystemExit("ring buffer empty/absent; start it explicitly: "
                         "deskdive-tool watch start --yes-i-want-recording ...")
    cutoff = time.time() - seconds
    segments = []
    for name in sorted(os.listdir(base)):
        try:
            stamp = int(name.split("_")[1]) / 1000.0
        except (IndexError, ValueError):
            continue
        if stamp + 5 >= cutoff:
            segments.append((stamp, os.path.join(base, name)))
    if not segments:
        raise SystemExit("no ring segments in the requested window")
    origin = segments[0][0]
    frames, wav_parts = [], []
    for stamp, seg_dir in segments:
        for name in sorted(os.listdir(seg_dir)):
            if name.startswith("frame_") and name.endswith(".jpg"):
                idx = int(name[6:8])
                frames.append((stamp - origin + idx, os.path.join(seg_dir, name)))
            elif name == "audio.wav":
                wav_parts.append((stamp, os.path.join(seg_dir, name)))
    os.makedirs(out_dir, exist_ok=True)
    merged_wav = None
    if wav_parts:
        merged_wav = os.path.join(out_dir, "audio_16k.wav")
        rate_all, samples_all = None, []
        for _, part in sorted(wav_parts):
            rate, samples = read_wav_mono(part)
            rate_all = rate
            samples_all.extend(samples)
        slice_wav(rate_all, samples_all, 0, len(samples_all) / rate_all, merged_wav)
    duration = (segments[-1][0] - origin) + 5
    return analyze_frames(frames, merged_wav, out_dir, lang, do_stt, True,
                          {"kind": "ring-recent", "duration_s": round(duration, 1),
                           "window_s": seconds, "segments": len(segments)})


# ---------------------------------------------------------------- CLI

def default_out(tag):
    stamp = time.strftime("%Y%m%d-%H%M%S")
    return os.path.join(STATE_DIR, "runs", f"{stamp}-{tag}")


def main(argv=None):
    parser = argparse.ArgumentParser(prog="deskdive-perceive", description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("analyze", help="video/audio file -> fused timeline")
    p.add_argument("path")
    p.add_argument("--out", default=None)
    p.add_argument("--max-frames", type=int, default=24)
    p.add_argument("--lang", default="pt")
    p.add_argument("--scene-threshold", type=float, default=0.35)
    p.add_argument("--no-ocr", action="store_true")
    p.add_argument("--no-stt", action="store_true")
    p = sub.add_parser("capture", help="segmented screen/window + audio capture")
    p.add_argument("--source", choices=["screen", "window"], default="screen")
    p.add_argument("--duration", type=float, default=10)
    p.add_argument("--fps", type=float, default=1)
    p.add_argument("--audio", choices=["mic", "monitor", "both", "none"], default="monitor")
    p.add_argument("--out", default=None)
    p.add_argument("--lang", default="pt")
    p.add_argument("--no-stt", action="store_true")
    p.add_argument("--dry-run", action="store_true")
    p = sub.add_parser("watch", help="explicit ring buffer (off by default)")
    p.add_argument("action", choices=["start", "stop", "status", "wipe"])
    p.add_argument("--source", choices=["screen", "window", "synthetic"], default="screen")
    p.add_argument("--audio", choices=["mic", "monitor", "both", "none"], default="monitor")
    p.add_argument("--retention", type=int, default=120)
    p.add_argument("--yes-i-want-recording", action="store_true")
    p = sub.add_parser("recent", help="what just happened (ring buffer)")
    p.add_argument("--seconds", type=float, default=60)
    p.add_argument("--out", default=None)
    p.add_argument("--lang", default="pt")
    p.add_argument("--no-stt", action="store_true")
    p = sub.add_parser("_watch-daemon")
    p.add_argument("--source", default="screen")
    p.add_argument("--audio", default="monitor")
    p.add_argument("--retention", type=int, default=120)
    args = parser.parse_args(argv)
    if args.cmd == "analyze":
        timeline = analyze_file(args.path, args.out or default_out("analyze"),
                                max_frames=args.max_frames, lang=args.lang,
                                do_ocr=not args.no_ocr, do_stt=not args.no_stt,
                                scene_threshold=args.scene_threshold)
        print(json.dumps(summarize(timeline), ensure_ascii=False))
    elif args.cmd == "capture":
        plan = {"source": args.source, "duration_s": args.duration,
                "fps": min(args.fps, 2.0), "audio": args.audio,
                "audio_device": audio_device(args.audio)
                if args.audio in ("mic", "monitor") else args.audio,
                "frame_grabber": "spectacle -b -n " + ("-a" if args.source == "window" else "-f"),
                "caps": {"max_duration_s": MAX_CAPTURE_S, "max_fps": 2}}
        if args.dry_run:
            print(json.dumps({"dry_run": True, "plan": plan}, ensure_ascii=False))
            return
        timeline = capture(args.source, args.duration, args.fps, args.audio,
                           args.out or default_out("capture"), args.lang,
                           do_stt=not args.no_stt)
        print(json.dumps(summarize(timeline), ensure_ascii=False))
    elif args.cmd == "watch":
        if args.action == "start":
            print(json.dumps(watch_start(args.source, args.audio, args.retention,
                                         args.yes_i_want_recording), ensure_ascii=False))
        elif args.action == "stop":
            print(json.dumps(watch_stop(), ensure_ascii=False))
        elif args.action == "status":
            print(json.dumps(watch_status(), ensure_ascii=False))
        elif args.action == "wipe":
            print(json.dumps(watch_wipe(), ensure_ascii=False))
    elif args.cmd == "recent":
        timeline = recent(args.seconds, args.out or default_out("recent"),
                          args.lang, do_stt=not args.no_stt)
        print(json.dumps(summarize(timeline), ensure_ascii=False))
    elif args.cmd == "_watch-daemon":
        watch_daemon(args.source, args.audio, args.retention)


if __name__ == "__main__":
    main()
