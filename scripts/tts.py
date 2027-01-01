# /// script
# requires-python = "==3.12.*"
# dependencies = [
#   "kokoro-onnx",
#   "sounddevice",
#   "numpy",
# ]
# ///

import argparse
import json
import os
import queue
import re
import sys
import threading
import time

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", line_buffering=True)
if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8")
if hasattr(sys.stderr, "reconfigure"):
    sys.stderr.reconfigure(encoding="utf-8", line_buffering=True)

_emit_lock = threading.Lock()


def emit(payload: dict) -> bool:
    line = json.dumps(payload, ensure_ascii=False)
    with _emit_lock:
        try:
            print(line, flush=True)
            return True
        except (BrokenPipeError, OSError, ValueError):
            return False


def log(msg: str) -> None:
    try:
        print(f"[tts] {msg}", file=sys.stderr, flush=True)
    except (BrokenPipeError, OSError, ValueError):
        pass


def infer_lang(voice: str) -> str:
    if voice.startswith(("bf_", "bm_")):
        return "en-gb"
    return "en-us"


def split_sentences(text: str) -> list[str]:
    parts = [p.strip() for p in re.split(r"(?<=[.!?])\s+", text.strip()) if p.strip()]
    return parts if parts else ([text.strip()] if text.strip() else [])


def resolve_model_path(models_dir: str) -> str:
    for filename in ("kokoro-v1.0.fp16.onnx", "kokoro-v1.0.int8.onnx"):
        candidate = os.path.join(models_dir, filename)
        if os.path.isfile(candidate):
            return candidate
    return os.path.join(models_dir, "kokoro-v1.0.fp16.onnx")


def load_kokoro(model_path: str, voices_path: str):
    import onnxruntime as ort
    from kokoro_onnx import Kokoro

    so = ort.SessionOptions()
    so.inter_op_num_threads = 1
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    so.log_severity_level = 3  # Silence noisy constant_folding warnings

    sess = ort.InferenceSession(
        model_path,
        sess_options=so,
        providers=["CPUExecutionProvider"],
    )
    return Kokoro.from_session(sess, voices_path)


def main() -> int:
    parser = argparse.ArgumentParser(description="Beck local Kokoro ONNX TTS worker")
    parser.add_argument("--models-dir", required=True)
    parser.add_argument("--voice", default="af_heart")
    parser.add_argument("--speed", type=float, default=1.0)
    args = parser.parse_args()

    model_path = resolve_model_path(args.models_dir)
    voices_path = os.path.join(args.models_dir, "voices-v1.0.bin")

    if not os.path.isfile(model_path):
        msg = f"Missing Kokoro model file: {model_path}"
        log(msg)
        emit({"event": "error", "message": msg})
        return 1

    if not os.path.isfile(voices_path):
        msg = f"Missing Kokoro voices file: {voices_path}"
        log(msg)
        emit({"event": "error", "message": msg})
        return 1

    try:
        import numpy as np
        import sounddevice as sd

        t_load = time.perf_counter()
        kokoro = load_kokoro(model_path, voices_path)
        load_ms = (time.perf_counter() - t_load) * 1000.0
        log(f"loaded {os.path.basename(model_path)} on CPUExecutionProvider in {load_ms:.0f}ms")

        # Silent warmup synthesis so the first user query pays no cold-start penalty.
        t_warm = time.perf_counter()
        kokoro.create("Ready.", voice=args.voice, speed=args.speed, lang=infer_lang(args.voice))
        warm_ms = (time.perf_counter() - t_warm) * 1000.0
        log(f"warmup complete in {warm_ms:.0f}ms")
    except Exception as exc:
        log(f"initialization error: {exc}")
        emit({"event": "error", "message": str(exc)})
        return 1

    speak_q: queue.Queue = queue.Queue()
    audio_q: queue.Queue = queue.Queue(maxsize=2)
    quit_evt = threading.Event()
    state_lock = threading.Lock()
    audio_play_lock = threading.Lock()
    state: dict = {"gen": 0, "inflight_gen": None, "inflight_session_id": None}

    def drain_queue(q: queue.Queue) -> None:
        while True:
            try:
                q.get_nowait()
            except queue.Empty:
                break

    def stop_audio_now() -> None:
        with audio_play_lock:
            try:
                stream = sd.get_stream()
                if stream is not None:
                    try:
                        stream.abort()
                    except Exception:
                        pass
            except Exception:
                pass
            try:
                sd.stop()
            except Exception:
                pass

    def emit_session_event(event_name: str, session_id: int | None, extra: dict | None = None) -> bool:
        payload: dict = {"event": event_name}
        if session_id is not None:
            payload["session_id"] = session_id
        if extra:
            payload.update(extra)
        return emit(payload)

    def cancel_current(emit_stopped: bool) -> int:
        with state_lock:
            state["gen"] += 1
            new_gen = state["gen"]
            prev_inflight = state["inflight_gen"]
            prev_session_id = state["inflight_session_id"]
            state["inflight_gen"] = None
            state["inflight_session_id"] = None
        drain_queue(speak_q)
        drain_queue(audio_q)
        stop_audio_now()
        if emit_stopped and prev_inflight is not None:
            emit_session_event("stopped", prev_session_id)
        return new_gen

    def put_audio_item(item, req_gen: int) -> bool:
        while not quit_evt.is_set():
            with state_lock:
                if req_gen != state["gen"]:
                    return False
            try:
                audio_q.put(item, timeout=0.05)
                return True
            except queue.Full:
                continue
        return False

    def playback_loop() -> None:
        speaking_gen: int | None = None
        while not quit_evt.is_set():
            try:
                item = audio_q.get(timeout=0.05)
            except queue.Empty:
                continue

            if item is None or quit_evt.is_set():
                break

            kind = item[0]
            req_gen = item[1]
            session_id = item[2]

            with state_lock:
                if req_gen != state["gen"]:
                    continue

            if kind == "audio":
                _, _, _, audio, sample_rate = item
                if speaking_gen != req_gen:
                    speaking_gen = req_gen
                    if not emit_session_event("speaking", session_id):
                        quit_evt.set()
                        break

                started_playback = False
                with audio_play_lock:
                    with state_lock:
                        still_valid = req_gen == state["gen"] and not quit_evt.is_set()
                    if still_valid:
                        sd.play(audio, samplerate=sample_rate, blocking=False)
                        started_playback = True

                if not started_playback:
                    continue

                while not quit_evt.is_set():
                    with state_lock:
                        if req_gen != state["gen"]:
                            stop_audio_now()
                            break
                    try:
                        stream = sd.get_stream()
                        if stream is None or not stream.active:
                            break
                    except Exception:
                        break
                    time.sleep(0.005)

            elif kind == "end":
                should_emit_done = False
                with state_lock:
                    if state["inflight_gen"] == req_gen and state["gen"] == req_gen:
                        state["inflight_gen"] = None
                        state["inflight_session_id"] = None
                        should_emit_done = True
                if speaking_gen == req_gen:
                    speaking_gen = None
                if should_emit_done:
                    emit_session_event("done", session_id)

    def stdin_loop() -> None:
        try:
            while not quit_evt.is_set():
                raw_line = sys.stdin.readline()
                if not raw_line:
                    break
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except json.JSONDecodeError as exc:
                    log(f"invalid JSON command: {exc}")
                    continue

                if not isinstance(msg, dict):
                    continue

                cmd = str(msg.get("cmd", "")).strip().lower()
                if cmd == "quit":
                    cancel_current(emit_stopped=False)
                    quit_evt.set()
                    speak_q.put(None)
                    try:
                        audio_q.put_nowait(None)
                    except queue.Full:
                        pass
                    return
                elif cmd == "stop":
                    cancel_current(emit_stopped=True)
                elif cmd == "speak":
                    text = str(msg.get("text", "")).strip()
                    voice = str(msg.get("voice") or args.voice).strip() or args.voice
                    raw_session_id = msg.get("session_id")
                    session_id = (
                        int(raw_session_id)
                        if isinstance(raw_session_id, int) and not isinstance(raw_session_id, bool)
                        else None
                    )
                    try:
                        speed = float(msg.get("speed", args.speed))
                    except (TypeError, ValueError):
                        speed = args.speed
                    speed = max(0.5, min(2.0, speed))
                    with state_lock:
                        state["gen"] += 1
                        req_gen = state["gen"]
                        state["inflight_gen"] = req_gen
                        state["inflight_session_id"] = session_id
                    drain_queue(speak_q)
                    drain_queue(audio_q)
                    stop_audio_now()
                    speak_q.put((req_gen, session_id, text, voice, speed))
        except (BrokenPipeError, OSError, ValueError):
            pass
        finally:
            cancel_current(emit_stopped=False)
            quit_evt.set()
            speak_q.put(None)
            try:
                audio_q.put_nowait(None)
            except queue.Full:
                pass

    playback_thread = threading.Thread(target=playback_loop, daemon=True)
    playback_thread.start()

    stdin_thread = threading.Thread(target=stdin_loop, daemon=True)
    stdin_thread.start()

    if not emit({"event": "ready", "voice": args.voice}):
        return 0

    try:
        while not quit_evt.is_set():
            try:
                item = speak_q.get(timeout=0.05)
            except queue.Empty:
                continue

            if item is None or quit_evt.is_set():
                break

            req_gen, session_id, text, voice, speed = item

            with state_lock:
                if req_gen != state["gen"] or quit_evt.is_set():
                    continue

            try:
                sentences = split_sentences(text)
                if not sentences:
                    put_audio_item(("end", req_gen, session_id), req_gen)
                    continue

                lang = infer_lang(voice)
                total = len(sentences)
                cancelled = False

                for idx, sentence in enumerate(sentences, start=1):
                    with state_lock:
                        if req_gen != state["gen"] or quit_evt.is_set():
                            cancelled = True
                            break

                    t0 = time.perf_counter()
                    samples, sample_rate = kokoro.create(
                        sentence,
                        voice=voice,
                        speed=speed,
                        lang=lang,
                    )
                    synth_ms = (time.perf_counter() - t0) * 1000.0

                    with state_lock:
                        if req_gen != state["gen"] or quit_evt.is_set():
                            cancelled = True
                            break

                    audio = np.asarray(samples, dtype=np.float32)
                    if audio.size == 0:
                        continue

                    audio_ms = (audio.size / float(sample_rate)) * 1000.0
                    log(
                        f"synth {idx}/{total} ({len(sentence)} chars, {audio_ms:.0f}ms audio) in {synth_ms:.0f}ms"
                    )

                    if not put_audio_item(("audio", req_gen, session_id, audio, sample_rate), req_gen):
                        cancelled = True
                        break

                if not cancelled and not quit_evt.is_set():
                    put_audio_item(("end", req_gen, session_id), req_gen)
            except Exception as exc:
                log(f"speak error: {exc}")
                should_emit_err = False
                with state_lock:
                    if state["inflight_gen"] == req_gen:
                        state["inflight_gen"] = None
                        state["inflight_session_id"] = None
                        should_emit_err = True
                if should_emit_err:
                    emit_session_event("error", session_id, {"message": str(exc)})
                    emit_session_event("stopped", session_id)
    except KeyboardInterrupt:
        pass
    finally:
        quit_evt.set()
        stop_audio_now()
        try:
            audio_q.put_nowait(None)
        except queue.Full:
            pass

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
