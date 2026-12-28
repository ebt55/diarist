# Eval: live recording on the Vulkan runtime package (24 Dec 2026)

Does live recording work on the Vulkan package with two sessions at once, the microphone and the system audio, as Diarist records? Runtime NeMo-Speech.cpp 0.2.0, the version Diarist ships.

**Result: not as beta.2 to beta.7 start it. With the runtime's ASR batching on, which is `serve`'s default, two Vulkan sessions lose 92 to 98 percent of the words on both channels, in all 17 runs, with both speech models.** Nothing reports it: no error, no abort, no restart, normal latency on the few words that arrive, and a normal end of the session. With `--asr.batching.enabled=false` both channels get their words, in every run. Diarist now passes that flag on Vulkan only.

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

Identical audio cannot show words crossing from one channel to the other. `ships_two_distinct_channels` plays the AMI meeting as System and a synthesised voice as Mic, with overlap, silences at different times and a known last sentence. System has 139 words, Mic 60. Each limit it checks is at the top of `crates/core/tests/live_ws_gpu/score.rs`, with the healthy and broken values it lies between.

Three runs per setup, on 25 Dec 2026, on a PC with nothing else running (the note under "Speed and memory"). Every run of a setup gave the same number of words.

| Setup | System words | Mic words | Word recall, System / Mic | Verdict |
|---|---|---|---|---|
| Vulkan EN, app's rule (batching off) | 132 | 60 | 0.94 / 0.98 | passes 3 of 3 |
| Vulkan 3.5, app's rule (batching off) | 129 | 60 | 0.92 / 0.98 | passes 3 of 3 |
| Vulkan EN, batching on | **5** | **4** | 0.04 / 0.07 | fails 3 of 3 |
| Vulkan 3.5, batching on | **6** | **4** | 0.04 / 0.05 to 0.07 | fails 3 of 3 |
| Vulkan EN, 1 session, batching on (1 run) | 132 | 60 | 0.94 / 0.98 | passes |
| Vulkan 3.5, 1 session, batching on (1 run) | 129 | 60 | 0.92 / 0.98 | passes |
| CUDA EN, batching on (what ships) | 136 | 60 | 0.97 / 0.98 | passes 3 of 3 |
| CUDA 3.5, batching on (what ships) | 129 | 58 | 0.92 / 0.95 | passes 3 of 3 |

In every healthy run no word of one channel appeared in the other, no word came during silence, every speaker tag matched, all of the last four words arrived, each session ended with `Done` in under 0.3 s, and the server never restarted.

An earlier run of CUDA EN with batching off gave the 132 words Vulkan gives with batching off, down to one misheard phrase ("Hi I'm David and I'm supposed to be an industrial", half its words). So the 4 words between 132 and 136 come from batching, not from Vulkan. This is one minute of audio; it says nothing about accuracy in general.

## Speed and memory

The same runs. Other programs used 0.15 to 0.57 of 24 CPU threads on average and at most 8 percent of the GPU; a run over 2.4 threads would not have counted. Seconds, the range over three runs:

| Setup | First word, median: System / Mic | First word, p90: System / Mic | A said word on its way, median | slowest word | GPU memory, peak over the level before |
|---|---|---|---|---|---|
| Vulkan EN | 0.47 / 0.55 to 0.57 | 0.65 / 0.63 | 0.57 to 0.60 | 1.18 | 958 MiB |
| Vulkan 3.5 | 0.46 to 0.51 / 0.48 to 0.49 | 0.60 to 0.62 / 0.58 to 0.59 | 0.60 to 0.68 | 1.18 | 989 MiB |
| CUDA EN | 0.42 / 0.55 to 0.56 | 0.66 to 0.73 / 0.59 to 0.61 | 0.54 to 0.58 | 1.25 | 1,157 MiB |
| CUDA 3.5 | 0.47 to 0.50 / 0.45 to 0.46 | 0.61 / 0.54 to 0.57 | 0.59 to 0.67 | 1.25 | 1,183 to 1,189 MiB |

- **First word:** from the end of an utterance's first word to its arrival in Diarist. The limits are a median of 1.0 s and a p90 of 1.5 s per channel.
- **A said word on its way:** from the middle of a word as spoken to the first text that contains it (limits 1.35 and 3.0 s). It does not include drawing it on the screen.
- **Cold and warm:** a second minute on the same server gave the same words and the same latency within about 0.1 s, on all four setups (one run each). The server was ready 1.0 to 2.6 s after its start, with the files in the disk cache.
- **Memory** is NVIDIA's count for the whole card, so it is an upper bound. The budget is 2,048 MiB.
- With batching on, the failing Vulkan server also used 1.8 CPU threads, against 0.1 with batching off.

## 30-minute soak

The same test on a 30-minute fixture, one run per setup, as the app starts the server. It has more passages of the same meeting, and more sentences by the same voice, in the pattern of the first minute: System has 2,393 words, 82 scored phrases; Mic 2,354 words, 201 phrases. The limits were set before the first of these runs and not changed after it.

| | Vulkan EN | CUDA EN | Vulkan 3.5 | CUDA 3.5 |
|---|---|---|---|---|
| Verdict | passes | passes | passes | passes |
| System words | 2,089 | 2,109 | 2,034 | 2,037 |
| Mic words | 2,354 | 2,354 | 2,328 | 2,334 |
| Word recall in scored phrases, System / Mic | 0.95 / 0.99 | 0.96 / 0.99 | 0.92 / 0.98 | 0.93 / 0.98 |
| First word, median: System / Mic | 0.54 / 0.51 s | 0.49 / 0.47 s | 0.50 / 0.46 s | 0.47 / 0.43 s |
| First word, p90: System / Mic | 0.64 / 0.64 s | 0.61 / 0.61 s | 0.65 / 0.62 s | 0.62 / 0.59 s |
| A said word on its way, median / slowest | 0.60 / 1.36 s | 0.57 / 1.33 s | 0.66 / 1.37 s | 0.63 / 1.30 s |
| Longest speech without a word, System / Mic | 6.8 / 0.8 s | 6.9 / 0.8 s | 3.2 / 1.5 s | 3.2 / 1.6 s |
| Phrases under 0.6 recall (System; none on Mic) | 1 of 82 | 0 | 1 of 82 | 0 |
| GPU memory, peak over the level before | 962 MiB | 1,163 MiB | 992 MiB | 1,205 MiB |

No restart, no error in the server's log, no word of the other channel, every speaker with a tag of their own, and all of the last four words in every run. Memory grew by at most 16 MiB over the one-minute runs. Other programs used 0.21 to 0.36 of 24 CPU threads on average.

These runs test the server and the two sessions, not the missing-text check below, which sits in the recorder.

## The missing-text check against this failure

Since the same change, Diarist compares the speech-like sound of each channel with the words it got (`crates/core/src/audio/stall.rs`). This runs on every backend. The test here is the whole recording path: the recorder, the real server and Stop, set to transcribe again "Only on issues". One run per case:

| | EN, batching on | 3.5, batching on | EN, app's rule | 3.5, app's rule |
|---|---|---|---|---|
| Words that arrived, System / Mic | 5 / 4 | 8 / 3 | 138 / 60 | 123 / 60 |
| Warning shown for both channels after | 38.4 s | 40.7 s | never | never |
| After Stop | transcribed again | transcribed again | live text kept | live text kept |
| Stop took | 0.60 s | 0.25 s | 0.62 s | 0.59 s |

In the failing runs the sessions ended normally and the server reported nothing: only this check noticed. The recordings were complete when the second transcription was asked for.

What this does not show: a recording stopped before about 38 s gets no warning while it runs (it is transcribed again if at least 4 s of speech had no words); one minute of healthy audio says little about false alarms; a server that hangs was only simulated.

## What Diarist does

- `ServeConfig::batching` turns ASR batching off when the server computes on Vulkan. The device decides; for `auto` and `gpu`, the runtime folder does. A flag given in the extra arguments wins.
- The app and the CLI both start the server through it. The setting is part of the key that decides whether a warm server can be reused, of the log line and of the run's metadata (`live_batching`).
- CUDA, CPU and file transcription are started as before. File transcription does not use `serve`, and the runtime batches there only when it is given more than one file at once.

## Upstream (checked 25 Dec 2026)

- [Issue 89](https://github.com/NVIDIA/NeMo-Speech.cpp/issues/89), open: concurrent sessions fail with batching on Vulkan. It reports lost words and an abort (`GGML_ASSERT`) on an Intel GPU. The lost words are reproduced here; the abort is not: 0 in all runs.
- [Pull request 127](https://github.com/NVIDIA/NeMo-Speech.cpp/pull/127), open and not reviewed: a fix.
- Releases 0.3.1 and 0.4.0 do not contain it, so upgrading the runtime would not remove the need for the flag. An upgrade is a separate decision with its own tests.

The flag can go when a runtime with the fix passes `ships_two_distinct_channels` on Vulkan with `--asr.batching.enabled=true`, with both models, and the soak.

## Measured, and not measured

| Question | Status |
|---|---|
| Two Vulkan sessions with batching off, RTX 3080 | Measured, both models: 60 s three times, 30 minutes once |
| Recordings longer than 30 minutes | Not measured |
| How often the missing-text check raises a false alarm in long real recordings | Not measured with the real server beyond one minute; replays are in `stall.rs` |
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
