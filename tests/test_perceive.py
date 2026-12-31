#!/usr/bin/env python3
"""Unit tests for scripts/deskdive-perceive.py (stdlib unittest).

Run: python3 tests/test_perceive.py
No mic/screen/STT needed: synthetic audio + guardrail checks only.
"""
import importlib.util
import math
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "scripts", "deskdive-perceive.py")
spec = importlib.util.spec_from_file_location("deskdive_perceive", SCRIPT)
perceive = importlib.util.module_from_spec(spec)
spec.loader.exec_module(perceive)


def sine(freq, seconds, rate=16000, amp=0.5):
    return [amp * math.sin(2 * math.pi * freq * i / rate)
            for i in range(int(seconds * rate))]


def silence(seconds, rate=16000):
    return [0.0] * int(seconds * rate)


class PlanFrameTimes(unittest.TestCase):
    def test_scene_frames_prioritized_and_capped(self):
        plan = perceive.plan_frame_times(120, [10.0, 40.0, 90.0], max_frames=12)
        self.assertLessEqual(len(plan), 12)
        scene_ts = [t for t, is_scene in plan if is_scene]
        self.assertEqual(len(scene_ts), 3)
        for expected in (10.05, 40.05, 90.05):
            self.assertTrue(any(abs(t - expected) < 0.01 for t in scene_ts))

    def test_short_clip_dense_long_clip_capped(self):
        self.assertGreater(len(perceive.plan_frame_times(6, [], 24)), 6)
        self.assertLessEqual(len(perceive.plan_frame_times(3600, [], 24)), 24)
        self.assertLessEqual(len(perceive.plan_frame_times(3600, [], 999)), 60)

    def test_sorted_and_deduped(self):
        plan = perceive.plan_frame_times(20, [5.0, 5.1, 5.2], 24)
        times = [t for t, _ in plan]
        self.assertEqual(times, sorted(times))
        for a, b in zip(times, times[1:]):
            self.assertGreaterEqual(b - a, 0.35 - 1e-9)


class AudioEvents(unittest.TestCase):
    def test_silence_tone_silence(self):
        samples = silence(1) + sine(880, 1) + silence(1)
        events, chunks = perceive.audio_events(16000, samples)
        self.assertIn("tone", [e["kind"] for e in events])
        tone = next(e for e in events if e["kind"] == "tone")
        self.assertAlmostEqual(tone["start"], 1.0, delta=0.35)
        self.assertAlmostEqual(tone["end"], 2.0, delta=0.35)
        self.assertEqual(chunks, [])

    def test_continuous_tone_without_silence_not_swallowed(self):
        events, _ = perceive.audio_events(16000, sine(440, 2, amp=0.125))
        self.assertIn("tone", [e["kind"] for e in events])

    def test_click_isolated_burst(self):
        samples = silence(1) + sine(2000, 0.05, amp=0.9) + silence(1)
        events, _ = perceive.audio_events(16000, samples)
        self.assertIn("click", [e["kind"] for e in events])

    def test_speech_like_chunk_for_stt(self):
        rate = 16000
        samples = silence(0.5)
        for i in range(int(1.5 * rate)):
            t = i / rate
            env = 0.5 + 0.5 * math.sin(2 * math.pi * 4 * t)
            samples.append(env * 0.4 * (math.sin(2 * math.pi * 300 * t)
                                        + 0.6 * math.sin(2 * math.pi * 900 * t)
                                        + 0.3 * math.sin(2 * math.pi * 1800 * t)))
        samples += silence(0.5)
        events, chunks = perceive.audio_events(rate, samples)
        self.assertTrue(chunks, f"expected speech chunk, events={events}")
        self.assertAlmostEqual(chunks[0][0], 0.5, delta=0.6)


class Guardrails(unittest.TestCase):
    def test_watch_refuses_without_explicit_confirmation(self):
        with tempfile.TemporaryDirectory() as tmp:
            perceive.STATE_DIR = tmp
            with self.assertRaises(SystemExit):
                perceive.watch_start("screen", "mic", 120, confirmed=False)
            self.assertFalse(os.path.exists(os.path.join(tmp, "watch.json")))

    def test_wipe_only_inside_state_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            perceive.STATE_DIR = tmp
            os.makedirs(os.path.join(tmp, "ring", "seg_1"))
            result = perceive.watch_wipe()
            self.assertTrue(result["wiped"].startswith(tmp))
            self.assertFalse(os.path.exists(os.path.join(tmp, "ring")))

    def test_recent_without_ring_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            perceive.STATE_DIR = tmp
            with self.assertRaises(SystemExit):
                perceive.recent(60, os.path.join(tmp, "out"), "pt")


if __name__ == "__main__":
    unittest.main(verbosity=2)
