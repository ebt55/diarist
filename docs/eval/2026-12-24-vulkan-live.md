# Eval: live recording on the Vulkan runtime package (24 Dec 2026)

Does live recording work on the Vulkan package with two sessions at once, the microphone and the system audio, as Diarist records? Runtime NeMo-Speech.cpp 0.2.0, the version Diarist ships.

**Result: not as beta.2 to beta.7 start it. With the runtime's ASR batching on, which is `serve`'s default, two Vulkan sessions lose 92 to 98 percent of the words on both channels, in 8 of 8 runs, with both speech models.** Nothing reports it: no error, no abort, no restart, normal latency on the few words that arrive, and a normal end of the session. With `--asr.batching.enabled=false` both channels get their words, in 9 of 9 runs. Diarist now passes that flag on Vulkan only.

One card was tested, an NVIDIA RTX 3080. **AMD and Intel GPUs are unmeasured**, for the failure and for the fix.

## Setup

| Part | What ran |
|---|---|
| PC | Windows 11, Ryzen 9 5900X, RTX 3080 10 GB, driver 610.88 |
| Runtime | `nemo-speech-0.2.0-windows-x86_64-vulkan`, archive checked against `manifests/engine.json`; the CUDA package of the same version as the control |
| Models | Nemotron EN (`nemotron-speech-streaming-en-0.6b.q8_0.gguf`), Nemotron 3.5 (`nemotron-3.5-asr-streaming-0.6b.q8_0.gguf`), diarizer `Nemotron-3-Diarization.q8_0.gguf` |
| Audio | Public and synthetic only: AMI ES2002a (CC BY 4.0) and a Windows voice |
| Streaming | Real time, 100 ms frames, lookahead 6 (560 ms), 60 s unless a row says otherwise |

The launch line the app's own rule produces on Vulkan, read back from the server's log:

```
nemo-speech --json serve --asr-model <asr> --diar-model <diar> --device vulkan:0 --host 127.0.0.1 --port <free> --no-ui --asr.batching.state_arena_slots 2 --asr.endpointing.enable=true --asr.batching.enabled=false --asr.streaming.rnnt_right_context 6
```

"Batching on" is the same line without `--asr.batching.enabled=false`, or with `=true`.

## Test 1: the same audio on both channels

`streams_ami_in_real_time`: the first 60 s of ES2002a on both sessions. Words per session, System / Mic:

| Setup | EN | 3.5 | Verdict |
|---|---|---|---|
| Vulkan, 2 sessions, batching on | 5/9, 7/5, 8/6 | 8/3, 8/5, 5/9 | fails 6 of 6 |
| Vulkan, 2 sessions, batching off | 143/143, three times | 133/133, three times | passes 6 of 6 |
| Vulkan, 1 session, batching on | 143 | 133 | passes |
| CUDA, 2 sessions, batching on (what ships) | 143/143 | 133/133 | passes |

So the failure needs Vulkan, batching and two sessions together.

## Test 2: different speech on each channel

Identical audio cannot show words crossing from one channel to the other. `ships_two_distinct_channels` plays the AMI meeting as System and a synthesised voice as Mic, with overlap, silences at different times and a known last sentence. System has 139 words, Mic 60.

| Setup | System words | Mic words | Channel recall, System / Mic |
|---|---|---|---|
| Vulkan EN, app's rule (batching off), run 1 | 132 | 60 | 0.94 / 0.97 |
| Vulkan EN, app's rule (batching off), run 2 | 132 | 60 | 0.94 / 0.97 |
| Vulkan 3.5, app's rule (batching off) | 129 | 60 | 0.92 / 0.97 |
| Vulkan EN, batching on | **3** | **4** | 0.03 / 0.07 |
| Vulkan 3.5, batching on | **3** | **5** | 0.03 / 0.03 |
| Vulkan EN, 1 session, batching on | 132 | 60 | 0.94 / 0.97 |
| CUDA EN, batching on (what ships) | 136 | 60 | 0.97 / 0.97 |
| CUDA 3.5, batching on (what ships) | 129 | 58 | 0.92 / 0.93 |
| CUDA EN, batching off | 132 | 60 | 0.94 / 0.97 |

In the seven healthy runs no word of one channel appeared in the other, no word came during silence, every speaker tag matched, each session ended with `Done` in under 0.3 s, and the server never restarted.

CUDA with batching off gives the same words as Vulkan with batching off, down to one misheard phrase ("Hi I'm David and I'm supposed to be an industrial", half its words). So the 4 words between 132 and 136 come from batching, not from Vulkan. This is one minute of audio; it says nothing about accuracy in general.

<!-- TODO before commit: the verdict column with the final limits of score.rs, once the runs are rescored or repeated. -->

## Speed and memory

<!-- TODO before commit: the load-checked runs (3 per setup, cold and warm). Until then nothing here is a speed result. -->

## 30-minute soak

<!-- TODO before commit: Vulkan with the app's rule, EN and 3.5, and the CUDA control that calibrates the limits. -->

## The missing-text check against this failure

<!-- TODO before commit: the check in the live feed, run against the real server with batching on (must notice) and off (must stay quiet). -->

## What Diarist does

- `ServeConfig::batching` turns ASR batching off when the server computes on Vulkan. The device decides; for `auto` and `gpu`, the runtime folder does. A flag given in the extra arguments wins.
- The app and the CLI both start the server through it. The setting is part of the key that decides whether a warm server can be reused, of the log line and of the run's metadata (`live_batching`).
- CUDA, CPU and file transcription are started as before. File transcription does not use `serve`, and the runtime batches there only when it is given more than one file at once.

## Upstream (checked 24 Dec 2026)

- [Issue 89](https://github.com/NVIDIA/NeMo-Speech.cpp/issues/89), open: concurrent sessions fail with batching on Vulkan. It reports lost words and an abort (`GGML_ASSERT`) on an Intel GPU. The lost words are reproduced here; the abort is not: 0 in all runs.
- [Pull request 127](https://github.com/NVIDIA/NeMo-Speech.cpp/pull/127), open and not reviewed: a fix.
- Releases 0.3.1 and 0.4.0 do not contain it, so upgrading the runtime would not remove the need for the flag. An upgrade is a separate decision with its own tests.

The flag can go when a runtime with the fix passes `ships_two_distinct_channels` on Vulkan with `--asr.batching.enabled=true`, with both models, and the soak.

## Measured, and not measured

| Question | Status |
|---|---|
| Two Vulkan sessions with batching off, RTX 3080, 60 s | Measured, both models |
| AMD and Intel GPUs | **Not measured.** The fix avoids the code upstream names, but no run on such a card exists |
| Memory on AMD and Intel | **Not measured**, and the test cannot: it reads NVIDIA's counter only, for every process on the card together |
| Older NVIDIA cards and drivers | Not measured |
| Two overlapping sessions on the CPU package | Not measured. Upstream [issue 107](https://github.com/NVIDIA/NeMo-Speech.cpp/issues/107) reports them becoming very slow with batching on (0.3.0, Linux). Diarist advises against live recording on that package |
| The time from a word's arrival to its appearance on screen | Not measured; latency here ends where the text reaches Diarist |

## How to repeat it

The Bash commands behind the tables, from the repository root. A missing variable, model or runtime fails the test; it is never skipped as passed.

```bash
python -I tools/live_fixture/make.py --out <fixture folder>                 # 60 s; --seconds 1800 for the soak
export DIARIST_ENGINE_DIR=<package folder> DIARIST_MODELS_DIR=<models folder>
export DIARIST_LIVE_SESSIONS=2 DIARIST_LIVE_RIGHT_CONTEXT=6
export DIARIST_LIVE_ASR=nemotron-speech-streaming-en-0.6b.q8_0.gguf         # or the 3.5 file

# Test 1
DIARIST_LIVE_SECONDS=60 DIARIST_AMI_WAV=<ES2002a.Mix-Headset.wav> \
  cargo test --release -p diarist-core --test live_ws_gpu -- --ignored --nocapture --exact streams_ami_in_real_time

# Test 2
DIARIST_LIVE_FIXTURE=<fixture folder> \
  cargo test --release -p diarist-core --test live_ws_gpu -- --ignored --nocapture --exact ships_two_distinct_channels
```

- Batching on: add `DIARIST_LIVE_SERVE_ARGS=--asr.batching.enabled=true`. Batching off on CUDA: the same with `=false`.
- One session at a time: `DIARIST_LIVE_SESSIONS=1`. A second pass on the warm server: `DIARIST_LIVE_PASSES=2`.
