# /// script
# requires-python = "==3.12.*"
# dependencies = [
#   "openwakeword",
#   "onnxruntime",
#   "sounddevice",
#   "numpy",
# ]
# ///

import argparse
import glob
import json
import os
import queue
import sys
import threading

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")
if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8")

SAMPLE_RATE = 16000
CHUNK_SAMPLES = 1280


def emit(payload: dict) -> None:
    print(json.dumps(payload), flush=True)


def resolve_models(model_name: str, models_dir: str, custom_model: str | None):
    from openwakeword.utils import download_models

    os.makedirs(models_dir, exist_ok=True)
    melspec = os.path.join(models_dir, "melspectrogram.onnx")
    embedding = os.path.join(models_dir, "embedding_model.onnx")

    if custom_model and os.path.isfile(custom_model) and custom_model.lower().endswith(".onnx"):
        if not (os.path.isfile(melspec) and os.path.isfile(embedding)):
            download_models(model_names=[model_name], target_directory=models_dir)
        return custom_model, melspec, embedding

    pattern = os.path.join(models_dir, f"{model_name}*.onnx")
    matches = sorted(glob.glob(pattern))
    if not matches or not os.path.isfile(melspec) or not os.path.isfile(embedding):
        download_models(model_names=[model_name], target_directory=models_dir)
        matches = sorted(glob.glob(pattern))

    if not matches:
        raise FileNotFoundError(
            f"Could not find ONNX wake word model matching '{model_name}' in '{models_dir}'"
        )

    return matches[0], melspec, embedding


def main() -> int:
    parser = argparse.ArgumentParser(description="Beck local openWakeWord ONNX worker")
    parser.add_argument("--model", default="hey_jarvis")
    parser.add_argument("--models-dir", required=True)
    parser.add_argument("--custom-model", default=None)
    parser.add_argument("--threshold", type=float, default=0.5)
    args = parser.parse_args()

    try:
        import numpy as np
        import sounddevice as sd
        from openwakeword.model import Model

        wake_model_path, melspec_path, embedding_path = resolve_models(
            args.model, args.models_dir, args.custom_model
        )

        oww = Model(
            wakeword_models=[wake_model_path],
            inference_framework="onnx",
            melspec_model_path=melspec_path,
            embedding_model_path=embedding_path,
        )
    except Exception as exc:
        print(f"Wake word initialization error: {exc}", file=sys.stderr, flush=True)
        emit({"event": "error", "message": str(exc)})
        return 1

    audio_q: queue.Queue = queue.Queue(maxsize=32)
    cmd_q: queue.Queue[str] = queue.Queue()
    stop_evt = threading.Event()

    def stdin_loop() -> None:
        try:
            for line in sys.stdin:
                cmd = line.strip().upper()
                if cmd:
                    cmd_q.put(cmd)
                if cmd == "STOP":
                    break
        except Exception:
            pass
        finally:
            cmd_q.put("STOP")

    stdin_thread = threading.Thread(target=stdin_loop, daemon=True)
    stdin_thread.start()

    stream_holder = {"stream": None}
    paused = False

    def audio_callback(indata, frames, _time_info, status) -> None:
        if status:
            print(f"Wake word audio status: {status}", file=sys.stderr, flush=True)
        if frames > 0:
            chunk = np.asarray(indata[:, 0], dtype=np.int16).copy()
            try:
                audio_q.put_nowait(chunk)
            except queue.Full:
                pass

    def close_stream() -> None:
        stream = stream_holder["stream"]
        stream_holder["stream"] = None
        if stream is not None:
            try:
                stream.stop()
            except Exception:
                pass
            try:
                stream.close()
            except Exception:
                pass

    def open_stream() -> None:
        close_stream()
        while True:
            try:
                audio_q.get_nowait()
            except queue.Empty:
                break
        stream = sd.InputStream(
            samplerate=SAMPLE_RATE,
            channels=1,
            dtype="int16",
            blocksize=CHUNK_SAMPLES,
            callback=audio_callback,
        )
        stream.start()
        stream_holder["stream"] = stream

    try:
        open_stream()
    except Exception as exc:
        print(f"Wake word mic open error: {exc}", file=sys.stderr, flush=True)
        emit({"event": "error", "message": str(exc)})
        return 1

    loaded_name = next(iter(oww.models.keys()), args.model)
    emit({"event": "ready", "model": loaded_name})

    try:
        while not stop_evt.is_set():
            # Drain all pending control commands first.
            while True:
                try:
                    cmd = cmd_q.get_nowait()
                except queue.Empty:
                    break

                if cmd == "STOP":
                    stop_evt.set()
                    break
                elif cmd == "PAUSE":
                    paused = True
                    close_stream()
                    emit({"event": "paused"})
                elif cmd == "RESUME":
                    if hasattr(oww, "reset"):
                        oww.reset()
                    try:
                        open_stream()
                        paused = False
                        emit({"event": "resumed"})
                    except Exception as exc:
                        paused = True
                        print(f"Wake word resume error: {exc}", file=sys.stderr, flush=True)
                        emit({"event": "error", "message": str(exc)})

            if stop_evt.is_set():
                break

            if paused:
                try:
                    cmd = cmd_q.get(timeout=0.1)
                    cmd_q.put(cmd)
                except queue.Empty:
                    pass
                continue

            try:
                chunk = audio_q.get(timeout=0.1)
            except queue.Empty:
                continue

            predictions = oww.predict(chunk)
            for name, raw_score in predictions.items():
                score = float(raw_score)
                if score >= args.threshold:
                    paused = True
                    close_stream()
                    emit({"event": "wake", "model": name, "score": round(score, 4)})
                    break
    finally:
        close_stream()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
