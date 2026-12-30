# /// script
# requires-python = "==3.12.*"
# dependencies = [
#   "faster-whisper",
#   "av<16",
# ]
# ///

import json
import os
import sys

os.environ.setdefault("HF_HUB_DISABLE_SYMLINKS_WARNING", "1")

# Ensure UTF-8 stdio on Windows regardless of console codepage.
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")
if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8")

INITIAL_PROMPT = (
    "Beck. What time is it? Today's date. Play, pause, next, previous, mute, unmute, "
    "volume, sleep, lock, open, kill, Spotify, Discord, YouTube, GitHub, Google, Rust. "
    "Launch dev mode, play my liked songs on Spotify. "
    "Set a timer, countdown, pause timer, resume timer, cancel timer, done coding, leaving desk."
)


def load_model(model_size: str):
    from faster_whisper import WhisperModel

    return WhisperModel(model_size, device="cpu", compute_type="int8")


def transcribe_file(model, audio_path: str) -> str:
    if not os.path.isfile(audio_path):
        raise FileNotFoundError(f"Audio file not found: {audio_path}")

    segments, _ = model.transcribe(
        audio_path,
        language="en",
        beam_size=1,
        temperature=(0.0, 0.2, 0.4),
        repetition_penalty=1.15,
        vad_filter=True,
        vad_parameters=dict(min_silence_duration_ms=400, speech_pad_ms=250),
        condition_on_previous_text=False,
        initial_prompt=INITIAL_PROMPT,
    )
    return " ".join(segment.text.strip() for segment in segments if segment.text.strip())


def serve(model_size: str) -> int:
    model = load_model(model_size)
    print(json.dumps({"ready": True}), flush=True)

    for raw_line in sys.stdin:
        audio_path = raw_line.strip()
        if not audio_path:
            continue
        if audio_path == "__EXIT__":
            break
        try:
            text = transcribe_file(model, audio_path)
            print(json.dumps({"text": text, "error": None}), flush=True)
        except Exception as exc:
            print(json.dumps({"text": "", "error": str(exc)}), flush=True)

    return 0


def main() -> int:
    model_size = os.environ.get("BECK_WHISPER_MODEL", "base.en")

    if len(sys.argv) >= 2 and sys.argv[1] == "--serve":
        if len(sys.argv) >= 3:
            model_size = sys.argv[2]
        return serve(model_size)

    if len(sys.argv) < 2:
        print("Usage: transcribe.py [--serve | <audio_path>] [model_size]", file=sys.stderr)
        return 2

    audio_path = sys.argv[1]
    if len(sys.argv) >= 3:
        model_size = sys.argv[2]

    model = load_model(model_size)
    print(transcribe_file(model, audio_path), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
