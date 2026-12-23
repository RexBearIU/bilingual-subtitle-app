"""Stream a clip to Gemini Live Translate in real time and log what comes back.

The docs do not say whether `inputTranscription` / `outputTranscription` arrive
as growing prefixes, as deltas, or once per sentence — and that decides how the
app must merge them into subtitle slots. This measures it instead of guessing.

Audio is sent as 100 ms frames of 16 kHz s16le PCM, paced at wall-clock speed
so the server sees what the live app would send. Every server message is
logged with its arrival time; the raw log goes to `bench/out/gemini_live.jsonl`.

Uses the Google AI Studio key the translation providers already use
(`TRANSLATE_AISTUDIO_API_KEY`, from the environment or the repo's `.env`).
Audio leaves the machine: it is sent to Google.

    python bench/probe_gemini_live.py bench/sample.wav --target zh-Hant
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import sys
import time
import wave
from pathlib import Path

import websockets

ROOT = Path(__file__).resolve().parent.parent
URL = (
    "wss://generativelanguage.googleapis.com/ws/"
    "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
)
FRAME_BYTES = 3200  # 100 ms of 16 kHz s16le mono


def api_key() -> str:
    key = os.environ.get("TRANSLATE_AISTUDIO_API_KEY", "").strip()
    if not key and (ROOT / ".env").exists():
        for line in (ROOT / ".env").read_text(encoding="utf-8").splitlines():
            if line.startswith("TRANSLATE_AISTUDIO_API_KEY="):
                key = line.split("=", 1)[1].strip()
    if not key:
        sys.exit("TRANSLATE_AISTUDIO_API_KEY is not set (env or .env)")
    return key


def read_pcm(path: Path) -> bytes:
    with wave.open(str(path)) as w:
        if (w.getnchannels(), w.getframerate(), w.getsampwidth()) != (1, 16000, 2):
            sys.exit("need a 16 kHz mono 16-bit WAV")
        return w.readframes(w.getnframes())


async def run(args: argparse.Namespace) -> None:
    pcm = read_pcm(Path(args.clip))
    out = ROOT / "bench" / "out" / "gemini_live.jsonl"
    out.parent.mkdir(parents=True, exist_ok=True)

    setup = {
        "setup": {
            "model": f"models/{args.model}",
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "translationConfig": {"targetLanguageCode": args.target},
            },
            "inputAudioTranscription": {},
            "outputAudioTranscription": {},
        }
    }

    t0 = time.monotonic()
    audio_bytes = 0
    with out.open("w", encoding="utf-8") as log:
        async with websockets.connect(
            f"{URL}?key={api_key()}", max_size=None
        ) as ws:
            await ws.send(json.dumps(setup))
            # Read setupComplete before the receiver task owns recv().
            await ws.recv()
            print(f"{time.monotonic() - t0:6.2f}s  setup complete")
            t_audio = time.monotonic()

            async def sender() -> None:
                for i in range(0, len(pcm), FRAME_BYTES):
                    frame = pcm[i : i + FRAME_BYTES]
                    await ws.send(json.dumps({"realtimeInput": {"audio": {
                        "mimeType": "audio/pcm;rate=16000",
                        "data": base64.b64encode(frame).decode(),
                    }}}))
                    # Pace to real time against the clock, not per-sleep drift.
                    await asyncio.sleep(max(0, t_audio + (i + FRAME_BYTES) / 32000 - time.monotonic()))
                await ws.send(json.dumps({"realtimeInput": {"audioStreamEnd": True}}))
                print(f"{time.monotonic() - t0:6.2f}s  audio sent")

            async def receiver() -> None:
                nonlocal audio_bytes
                async for raw in ws:
                    t = time.monotonic() - t0
                    msg = json.loads(raw)
                    sc = msg.get("serverContent", {})
                    for part in sc.get("modelTurn", {}).get("parts", []):
                        data = part.get("inlineData", {}).get("data")
                        if data:
                            audio_bytes += len(base64.b64decode(data))
                            part["inlineData"]["data"] = f"<{len(data)} b64>"
                    log.write(json.dumps({"t": round(t, 3), **msg}, ensure_ascii=False) + "\n")
                    for k in ("inputTranscription", "outputTranscription"):
                        if k in sc:
                            tr = sc[k]
                            tag = "SRC" if k.startswith("input") else "DST"
                            print(f"{t:6.2f}s  {tag} [{tr.get('languageCode', '')}] {tr.get('text', '')!r}")
                    for k in ("turnComplete", "generationComplete", "interrupted"):
                        if sc.get(k):
                            print(f"{t:6.2f}s  -- {k}")
                    if "goAway" in msg:
                        print(f"{t:6.2f}s  goAway {msg['goAway']}")
                    if "usageMetadata" in msg:
                        log.flush()

            recv = asyncio.create_task(receiver())
            await sender()
            try:
                await asyncio.wait_for(recv, timeout=args.tail)
            except asyncio.TimeoutError:
                pass

    print(f"\n{audio_bytes / 48000:.1f}s of translated audio received (discarded)")
    print(f"raw log: {out}")


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("clip")
    p.add_argument("--target", default="zh-Hant")
    p.add_argument("--model", default="gemini-4-live-translate")
    p.add_argument("--tail", type=float, default=8.0, help="seconds to wait after audio ends")
    asyncio.run(run(p.parse_args()))


if __name__ == "__main__":
    main()
