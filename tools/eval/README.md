# tools/eval

Dev-only evaluation harness (Phase 4, `docs/plans/05-phase4-eval-harness.md`). It runs the app's own `diarist-cli transcribe` over a fixed set of the user's Zoom meetings plus AMI ES2002a, scores the result against references and writes a table to `docs/eval/<yyyy-mm-dd>-<config>.md`. Nothing here ships with the app, and none of the user's recordings or transcripts are ever copied into the repo.

| File | What it does |
|---|---|
| `run.py` | Converts audio, runs diarist-cli per session and config, stores the run with its identity, scores it, writes the report |
| `identity.py` | What a run was made with (audio, runtime, diarist-cli, models, settings, environment, device), the comparison that decides whether a stored run may be used again, where runs are stored, and how reports describe them |
| `metrics.py` | DER (collar 0.25 and 0), JER, speaker-count error, WDER (overall and near speaker changes), cpWER, tcpWER, DI-cpWER, ORC-WER. Definitions are in its docstring |
| `zoom_vtt_to_ref.py` | Zoom `*.transcript.vtt` to reference SegLST (JSONL), RTTM and a label-to-speaker-id sidecar |
| `ami_fetch.py` | AMI ES2002a WAV, RTTM and word-level manual annotation (downloads only what is missing) |
| `configs.toml` | The configurations: baselines, `--verbatim`, decoder lookahead and diarizer preset variants (per-config `engine_args`) |
| `fleurs_fetch.py` | About 10 minutes of the FLEURS test split per language (CC-BY-4.0) for the WER-only mode |
| `nemo_direct.py` | Runs `nemo-speech transcribe` directly with the app's file-job flags plus extra flags (spikes on runtime options the app does not pass) |
| `levers.py` | Analyses over cached runs: word-start offsets between configs, tag agreement with the standalone diarizer, transcript diffs, session-by-config tables, AMI misses, boosting and FLEURS per-utterance reports, punctuation share, `loops` (the repeated-token loop collapse measured on cached runs or on a copy of a data root, against the references and the Rust rule) `baseline` (per-group and pooled tables: cpWER, tcpWER, WER with del / ins / sub, WDER, DER, count error, gaps, speed) and `gaps-why` (every gap of 2 s or more of the EN and 3.5 runs by cause: quiet, overlapped, other; the other model's words inside it; docs/plans/18 section 3.2) |
| `gapfill.py` | The gap fill of docs/plans/18 section 3.3 from cached runs: builds the fused words JSON (EN primary, Nemotron 3.5's words in EN's stretches of at least G), replays it through the app's file import without the GPU, records run.json; `rule` applies the plan's decision rule to the scored configs |
| `gpu.py` | nvidia-smi sampling: waits for an idle GPU, records peak VRAM deltas |
| `public_data.py` | Shared helpers of the public-set fetch scripts: pinned curl downloads with SHA-256 checks, 16 kHz conversion, reference and session-list writing |
| `ami_test_fetch.py`, `icsi_fetch.py`, `notsofar_fetch.py`, `earnings22_fetch.py`, `alimeeting_fetch.py`, `summre_fetch.py`, `indic_fetch.py` | One per public set (docs/05 "Extend"): fetch a pinned slice into `.work/public/<set>/` and write its references and session list |
| `sessions.public.toml` | Committed session file of the public sets: includes the lists the fetch scripts write |
| `smoke.py` | Clip smoke test: cuts 2 to 5 minutes of a session, runs the runtime on it via `nemo_direct.py`, scores it |
| `sessions.example.toml` | Template for `sessions.toml` (gitignored, holds the private paths) |
| `test_metrics.py` | Synthetic sanity checks for the metrics and for `levers.py loops` against the Rust rule (no GPU, no private data) |
| `test_gapfill.py` | Synthetic checks of the gap fill (stretches, the 0.25 s margin, label mapping, the nearest-word fallback, the oracle) and of run.py's cache key for replayed configs |
| `test_identity.py` | Synthetic checks of the stored runs with tiny fake packages, models and a stand-in for diarist-cli: every identity field, runs that were not what was asked for, interrupted and failed runs, runs from before identities, `--metrics-only`, and what the report says about speed and mixed runtimes (no GPU, no private data) |
| `phase.py` | The phase control of docs/plans/18 section 3.5 from scored runs: deletions, gaps and AMI cpWER per offset against a base config, the band, and the new and gone gaps of 5 s or more |
| `names.py` | Spike L (word boosting for names, docs/plans/18 section 3.6): `pick` ranks the owner's Zoom meetings by name errors of a cached run (counts only), `score` reads nemo_direct runs against the kill rule |

## Setup

1. **uv** 0.13 or newer (`uv self update`). uv fetches Python 3.12 itself.
2. **meeteval needs C++20 on MSVC.** It ships only as source and its C++ uses designated initialisers, which MSVC rejects in its default mode. Pass the flag through MSVC's `CL` variable for the first sync (VS Build Tools 2022 with the C++ workload must be installed). From PowerShell:

   ```powershell
   cd tools\eval
   $env:CL = '/std:c++20'; uv sync
   ```

   From Git Bash, stop MSYS from rewriting the flag as a path: `MSYS2_ARG_CONV_EXCL='*' CL=/std:c++20 uv sync`. Later syncs reuse the cached wheel.
3. **diarist-cli**: build it once and copy it next to the harness, so a workspace rebuild by someone else does not change the binary mid-run:

   ```sh
   cargo build --release -p diarist-cli
   mkdir -p tools/eval/.bin && cp target/release/diarist-cli.exe tools/eval/.bin/
   ```

   Every run records the binary's SHA-256; a rebuilt binary makes the stored runs count as made by another build.
4. **Engine and models**: by default the repo's `engine\nemo-speech\nemo-speech-0.2.0-windows-x86_64-cuda` and `models\` (passed as `--engine-dir` / `--models-dir`). Override with `DIARIST_EVAL_ENGINE_DIR`, `DIARIST_EVAL_MODELS_DIR`, and `DIARIST_EVAL_CLI` for the binary. `DIARIST_EVAL_ENGINE_DIR` names one runtime package (the folder with `bin\nemo-speech.exe`); its backend decides the device.
5. **ffmpeg / ffprobe** on PATH (dev machine only; the app does not use them).
6. `cp sessions.example.toml sessions.toml` and fill in the paths; then `uv run python -I ami_fetch.py`.

Run every script with `python -I` (isolated mode): they read downloaded data, and `-I` keeps the data folders and environment out of the import path.

## Running

```sh
cd tools/eval
uv run python -I run.py --config nemotron35 --sessions aug2,aug9,seplog,ami
uv run python -I run.py --config nemotron35 --sessions all
uv run python -I run.py --config nemotron35 --sessions all --metrics-only   # never touches the GPU: rescores what is stored, labelled as such
uv run python -I run.py --config nemotron35 --sessions all --force          # transcribe again; the stored runs are kept
uv run python -I run.py --config nemotron35 --sessions all --no-diar-pass   # no standalone diarize pass: about half the GPU time
uv run python -I fleurs_fetch.py                                            # FLEURS slices, once
uv run python -I run.py --config nemotron35 --fleurs all                    # WER only, language tag given
uv run python -I run.py --config nemotron35 --fleurs all --fleurs-language auto
uv run python -I run.py --fleurs-report                                     # docs/eval/<date>-fleurs.md
uv run python -I test_metrics.py
uv run python -I test_identity.py
```

Before each transcription run.py waits until the GPU holds no more than the idle desktop (`DIARIST_EVAL_GPU_IDLE_MIB`, default 1600 MiB), then samples `nvidia-smi` during the run: `run.json` records the peak VRAM delta of the transcribe step and of the standalone diarize pass, and the wall time of the transcribe step alone (`asr_wall_s`, from engine.log creation to the runtime's words JSON). nvidia-smi samples the first NVIDIA GPU; for a CPU run, or a Vulkan run on another adapter, the VRAM fields are null and `vram_not_measured` says why. Only the GPU is waited for: measure speed on a PC that is otherwise idle.

Per session and config, run.py:

1. converts the audio once to 16 kHz mono PCM WAV with ffmpeg (`.work/wav/<session>-<start of the source's SHA-256>.wav`; a WAV that already is 16 kHz mono is used as is);
2. selects the config's ASR and diarizer in its own scratch data root (`.work/data/<config>`, SQLite DB plus audio) and runs `diarist-cli transcribe <wav> --language <lang> --rttm --format json --out ... [--engine-arg=<flag> ...]`;
3. exports the transcript RTTM (`diarist-cli export --format rttm`) and copies the standalone diarizer RTTM that `--rttm` keeps and the runtime's own words JSON (`engine.words.json`), all under `.work/runs/<config>/<session>/<run>/` with a `run.json` (wall times, the transcribe step's alone as `asr_wall_s`, VRAM, engine version, engine args, binary hash, the `identity` below, the `right_context`, `diar_preset` and `device` the CLI passed, `punctuation` and `collapse_loops` as the data root ran, the run's `loops` counts from `engine_info.loops`, and `diar_pass`, false with `--no-diar-pass`);
4. scores against the reference and writes `metrics.json` there, then the report.

### Stored runs

A finished run is stored with its `identity`: what it was made with. A plain run uses a stored one again only when a transcription now would have the same identity; then only the metrics are recomputed. The identity holds:

| Field | What it is |
|---|---|
| `audio` | SHA-256 of the samples of the 16 kHz WAV that is transcribed, the shift and the peak |
| `runtime` | One SHA-256 over the .exe and .dll files in the package's `bin`, and its backend. The folder name, version and per-file hashes are in `identity_info`, which is not compared: a copy of the package elsewhere is the same runtime |
| `cli` | SHA-256 of diarist-cli.exe. `manifests/models.json`, `engine.json` and `languages.json` are compiled into it |
| `models` | SHA-256 of the ASR, diarizer and (when on) punctuation files, of a `.meet.json` beside them, and for punctuation of the tokenizer and the ONNX Runtime DLL |
| `settings` | language, `engine_args`, `punctuation`, `collapse_loops`, diarization, the standalone diarize pass (a run that has it also serves `--no-diar-pass`) |
| `data_root` | What someone changed in the config's scratch data root: engine settings in its database, copies of the manifests, `models.user.json`, `languages.user.json` |
| `environment` | The `NEMO_SPEECH_*`, `GGML_*`, `CUDA_*`, `VK_*` and similar variables the runtime inherits (`NEMO_SPEECH_<CONFIG_KEY>` overrides any runtime setting) |
| `device` | The `--device` the package's backend implies, the adapter behind it as the package's own `nemo-speech --json doctor` names it, and the driver version (from nvidia-smi, or from Windows for an adapter that is not NVIDIA's) |

An `engine_args` item or variable that names a file or folder (`path` or `--flag=path`) is compared with that content too, but not with files named inside it. The log names every field that differs, for example `runtime.sha256: 1f0c... -> 9b2e...; device.device: cuda:0 -> vulkan:0`. After a run, run.py checks the command lines in engine.log and the device diarist-cli reports against the identity it started with. If another package, model or device ran, or a file changed meanwhile, it stops and stores nothing.

A plain run stops before any transcription, with the reason, in two cases:

- A field cannot be read now, for example because nvidia-smi or the doctor failed. Nothing can be compared then. Try again, or use `--force`; a run made without knowing a field is stored but never used again.
- All it could compare with is a run from before run.json had an `identity`. It says how many sessions and minutes a transcription would take. `--metrics-only` scores the old runs, `--force` transcribes.

Even a plain run that finds every session stored starts the package's doctor once, which initialises the backend for a second or two. So it touches the GPU: do not start it during a speed measurement. `--metrics-only` does not.

Each run has its own folder and stays there; nothing is replaced or moved. It counts as finished when its `run.json` is there, which is written last; a folder without one is a failed or interrupted run, kept for a look. A session that fails is logged, the others go on, and the exit code is 1. After a failed or interrupted `--force`, run.py prints the command that does only the missing sessions.

`levers.py`, `phase.py`, `gapfill.py` and `--metrics-only` read a session's current run: the one last made, or last reused by a plain run. Its name is in the session folder's `current.txt`; without that file it is the newest by the finish time in run.json. When a newer run is stored, a note says so. `--metrics-only --before 2026-12-24` scores the newest run finished before that date, for that command only. Runs from before identities are files directly in `.work/runs/<config>/<session>/`, the only place older checkouts of run.py read and write. Delete run folders by hand when the disk is needed; `.work/wav/<session>.wav` files without a hash in the name are from older checkouts and can be deleted too.

`--metrics-only` takes whatever is stored and needs neither runtime, models nor audio; the report says that nothing was compared and which settings are not the config's any more.

**Speed.** A report shows speed only for sessions transcribed for that report, by the same command (scoring after `--transcribe-only` finds stored runs). What a stored run took is in its run.json; `levers.py` and `--fleurs-report` show such times under a heading with "then". To measure speed, use `--force` on an idle PC. To compare two runtimes or backends, give each its own config (same settings, another name), so that `levers.py` can put them side by side. A report's Engine line comes from the runs. It says MIXED when two runs recorded different values, and "not all recorded, possibly different" when that cannot be told.

Report naming: sessions appear under their `label` (docs/05 shorthand such as "Aug 2", "Sep 5"); tables hold numbers only.

## Configs

| Config | ASR | Notes |
|---|---|---|
| `nemotron35` | nemotron-3.5 | default; `--language en` |
| `nemotron_en` | nemotron-en | fallback EN model, selected with `diarist-cli models select asr nemotron-en` in its own data root |
| `nemotron35_verbatim` | nemotron-3.5 | `--verbatim`: in nemo-speech 0.2.0 this disables ITN, not filler removal; no ITN grammars are configured, so it changes nothing |
| `en_rc_13`, `en_rc_max` | nemotron-en | decoder lookahead 1.12 s (`--asr.streaming.rnnt_right_context 13`; `-1` resolves to the same) |
| `n35_rc_3`, `n35_rc_13`, `n35_rc_max` | nemotron-3.5 | lookahead 320 ms, 1.12 s; `-1` resolves to 3 on the pinned GGUF |
| `en_rc_1`, `n35_rc_1`, `en_rc_6`, `n35_rc_6` | both | the live setting on the file path (0.1.0-beta.5, docs/plans/16 section 5): lookahead 160 ms (the runtime default, live up to 0.1.0-beta.4) and 560 ms (live since 0.1.0-beta.5), each with `--asr.diar.preset v3-streaming`, the live diarizer geometry, passed explicitly because a rebuilt diarist-cli otherwise applies the manifest's file values (docs/eval/2026-10-27-live-lookahead.md) |
| `n35_rc_13_diar_off`, `en_rc_13_diar_off` | both | lookahead 13 and `--asr.diar.preset v3-offline` passed explicitly (the measurements behind 0.1.0-beta.2's defaults) |
| `shipped_n35`, `shipped_en` | both | no `engine_args`: the app's own defaults. With a 0.1.0-beta.2 build (`tools/eval/.bin/diarist-cli.exe`; the earlier build is kept as `diarist-cli-0.1.0-beta.1.exe`) run.json records lookahead 13 and preset v3-offline, and `levers.py diff --a n35_rc_13_diar_off --b shipped_n35 --sessions ami,aug2,aug9,sep5,sep7,seplog,aug14` shows identical words, times and tags |
| `n35_rc_13_diar_off`, `en_rc_13_diar_off` | both | lookahead 1.12 s plus `--asr.diar.preset v3-offline` in the fused pass (21 s diarizer chunks); the standalone `--rttm` pass stays on `v3-streaming` |
| `shipped_en_loops_off` | nemotron-en | `shipped_en` with `collapse_loops = false`: the data root runs with `transcript.collapse_loops = off`, as every build before 0.1.0-beta.5, for comparisons with the older tables (docs/eval/2026-10-26-loop-collapse.md) |
| `shipped_en_ph0`, `_ph70`, `_ph20`, `_ph40` and the same for `shipped_n35` | both | the phase control on runtime 0.2.0 (docs/eval/2026-10-30-phase-control.md): `audio_shift_ms` -70, +20, +40 (0 for the control), loop collapse off as in research/19's cached runs |
| `shipped_en_peak3` | nemotron-en | the input scaled to a peak of -3 dBFS (`audio_peak_dbfs`), loop collapse off; report only (the same note) |
| `shipped_en_punct` | nemotron-en | `shipped_en` with `punctuation = true`: the data root runs with `transcript.punctuation = auto` and the manifest's punctuation model selected. Words, times and speakers are unchanged, so cpWER, tcpWER and WDER equal `shipped_en`'s; DER, JER and ORC-WER move because segments end at sentence ends (docs/eval/2026-10-26-punctuation.md section 12) |

To add a config, add a table to `configs.toml` with `asr`, `diarizer` (manifest names from `manifests/models.json`), `language`, a `description` and optionally `engine_args`: a list of flags for `nemo-speech transcribe`, one item per argument (`["--asr.streaming.rnnt_right_context", "13"]`). They reach the transcribe step only, not the standalone diarize pass. Two more optional keys prepare the audio: `audio_shift_ms` (positive: that much leading digital silence; negative: that much trimmed from the start; the hypothesis times are moved back before scoring) and `audio_peak_dbfs` (one gain, so the file's largest sample sits at that level). The prepared WAV goes to `.work/wav/<session>-<hash of the samples>.<variant>.wav`; both keys are in the identity and `run.json` records them with the gain and both WAVs' SHA-256.

Punctuation is off in every config's data root (run.py writes `transcript.punctuation = off`), so the tables measure the speech model and the diarizer. `punctuation = true` turns it on for one config (`auto`, with the manifest's required punctuation model, or the one named by `punctuation_model`); the model must be in the models folder, else `models select punctuation` fails and the run stops. The beta.5 release check (docs/eval/2026-10-27-beta5-release.md) ran copies of `shipped_en` and `shipped_n35` with `punctuation = true`, the app's own default.

The repeated-token loop collapse (docs/plans/16 section 12.3) runs at the app's default, on, in every config's data root (run.py writes `transcript.collapse_loops = on`); `collapse_loops = false` turns it off for one config. A build without the collapse makes run.py warn (the run has no `engine_info.loops`).

## Replayed configs (gap fill, no GPU)

Configs with a `replay` key (`en_replay`, `n35_replay`, `en_fill_n35_g10`, `_g15`, `_g20`, `n35_fill_en_g*`, `en_fill_oracle_g*`; docs/plans/18 section 3.3) are never transcribed. `gapfill.py run` builds each session's words JSON from the cached runtime words of other configs: the `replay` model's own words, plus, with `gap_fill`, the second model's words in the first model's stretches of at least `g_s` seconds without a word. It then imports that JSON through the app's file import, with the loop collapse and punctuation at the app's defaults, into `.work/data/<config>`, exports it, and writes run.json with every input's SHA-256. A stored replay is used again only when the words, the test binary, diarist-cli, the punctuation model and the settings are the same. `run.py --metrics-only` scores it like any cached run; without `--metrics-only` run.py refuses a replay config. `gapfill.py rule` applies the plan's decision rule to the scored configs. The import runs in the ignored test `punct::onnx::tests::cli_check_root` of diarist-core, so it needs that test binary (`cargo test --release --locked -p diarist-core --lib --no-run`) and a diarist-cli from the same tree. The punctuation entry's files must sit in `DIARIST_EVAL_MODELS_DIR`.

```sh
uv run python -I gapfill.py --sessions-file <sessions.toml> run --config en_fill_n35_g20 --sessions all     --source en=<runs>/rs_en_shipped --source n35=<runs>/rs_n35_shipped
uv run python -I run.py --config en_fill_n35_g20 --sessions-file <sessions.toml> --metrics-only --no-report
uv run python -I gapfill.py --sessions-file <sessions.toml> rule --public-sessions-file sessions.public.toml
```

The measurement and its verdict: `docs/eval/2026-10-30-gapfill.md`.

## WER-only mode (FLEURS)

`fleurs_fetch.py` streams `data/<config>/audio/test.tar.gz` and `test.tsv` of `google/fleurs` and stops after about 10 minutes per language (de, es, fr, it, pt, hi, ja, en; one recording per sentence, joined with 1.5 s of silence) into `.work/fleurs/<lang>/`. The parquet conversion is not used: each language is a single row group whose audio column is one dictionary page, so any read downloads the whole file. `run.py --fleurs <langs>` transcribes each slice with `--no-diarize` and scores the whole slice: WER with the harness normaliser for en; for the other languages NFKC, casefold and punctuation and symbols removed, with combining marks kept; CER for ja. `--fleurs-language given` passes the tag the runtime honours (`ja-JP`, `es-US`, `pt-BR`; bare `de`, `fr`, `it`, `hi`, `en`), `short` the app's bare code, `auto` detection.

## Public sets (docs/05 "Extend")

Seven public slices with human references cover what the Zoom set lacks: open discussions with overlap, distant microphones, phone calls, other languages, and punctuated word references. Sources, licences and the reasons for each slice: `docs/research/20-public-eval-data.md`. Each fetch script downloads a pinned slice into `.work/public/<set>/` (SHA-256 checked), converts the audio to 16 kHz mono, writes SegLST and RTTM references (`words_pc` holds the source's punctuation and casing where it has them) and a `sessions.toml` that `sessions.public.toml` includes:

```sh
uv run python -I ami_test_fetch.py                         # 0.61 GB  AMI EN2002a-d, Mix-Headset and Array1-01
uv run python -I icsi_fetch.py --prune                     # 0.47 GB  ICSI Bed004, Bed016, Bmr019, Bro018
uv run python -I notsofar_fetch.py                         # 0.41 GB  NOTSOFAR-1, 32 meetings, single-channel devices
uv run python -I earnings22_fetch.py --prune               # 0.07 GB  Earnings-22, eight calls
uv run python -I alimeeting_fetch.py --prune               # 3.67 GB  AliMeeting Eval (Mandarin), headset mix and array ch0
uv run python -I summre_fetch.py --prune                   # 4.44 GB  SUMM-RE ASRU subset (French), tracks summed
uv run --with pyarrow==21.0.0 python -I indic_fetch.py     # 0.63 GB  Indic DiarBench Hindi, near and far field (range reads)
```

`--prune` deletes the downloads once a set's outputs are written. The sizes above are what is downloaded (10.3 GB in all); what stays is 3.6 GB for all seven. Every input is checked against a SHA-256 pinned in its script. Then run them like the private sessions, with the public session file; the report goes to `docs/eval/<date>-<config>-public.md`:

```sh
uv run python -I run.py --config shipped_n35 --sessions-file sessions.public.toml
uv run python -I run.py --config shipped_en --sessions-file sessions.public.toml --groups pub-meeting,pub-far,pub-phone
uv run python -I smoke.py --session nsf-mtg32000 --start 60 --dur 180    # one clip, no full run
uv run python -I levers.py --sessions-file sessions.public.toml baseline --configs shipped_en,shipped_n35   # tables
```

metrics.json also carries the speaker-agnostic WER with its deletions, insertions and substitutions (`wer`, `w_del`, `w_ins`, `w_sub`) and the gap count of research/19 section 0 (`gaps`, `gaps_5s`: stretches of 2 s and 5 s or more without a hypothesis word that hold at least 3 reference words). meeteval refuses its ORC-based measures with more than 10 reference speakers (two Earnings-22 calls); DI-cpWER and ORC-WER are then NaN, the rest is scored. The 27 Oct 2026 beta.4 baseline on these sets is `docs/eval/2026-10-27-baseline-public.md`.

Sessions carry their own `language` (zh-CN, fr, hi in `pub-lang`): it is passed to diarist-cli instead of the config's, an English-only ASR config skips those sessions, and their text is scored with the multilingual normaliser (Mandarin per character). Agents sharing the PC can set `DIARIST_EVAL_LOCKS` to the folder holding `quiet.lock`; large downloads then pause while it exists.

## Adding a session

1. Add a table to `sessions.toml`: an id (`[sessions.sep4]`), a `label` in the docs/05 shorthand, `kind = "zoom"`, a `group` (`tuning`, `heldout`, `control`, `overlap`, `stress`) and the absolute `audio` (`*.m4a`) and `vtt` (`*.transcript.vtt`) paths. (Public sets are added by their fetch script instead; see above.)
2. Check the reference converts cleanly (counts only are printed; names stay in the sidecar under `.work/refs`):

   ```sh
   uv run python -I zoom_vtt_to_ref.py "<path>\<recording>.transcript.vtt" --session-id sep4 --out-dir .work/refs
   ```

3. `uv run python -I run.py --config nemotron35 --sessions sep4`.

Never put recording paths, participant names or transcript text in committed files; `sessions.toml`, `.work/` and `data/` are gitignored.

## Hand-correcting a reference

Zoom references are cue-level: speaker identity per cue is near ground truth, but word times inside a cue are interpolated and overlap is serialised. To make a word-accurate reference from the app's own output:

1. Run the session once, then export the app's transcript as SegLST:

   ```sh
   uv run python -I run.py --config nemotron35 --export-for-correction aug2
   ```

   This writes `data/eval/refs/aug2/draft.seglst.jsonl`, one segment per line: `{"session_id", "speaker", "start_time", "end_time", "words"}`.
2. Edit it in a text editor: give every segment the right speaker (any consistent ids, such as `S1`, `S2`), split segments at speaker changes, fix boundaries and words. Keep one JSON object per line.
3. Save it as `data/eval/refs/aug2/ref.seglst.jsonl`. Optionally add `ref.rttm` (otherwise the RTTM is derived from the segments).

A `ref.seglst.jsonl` under `data/eval/refs/<session>/` takes precedence over the Zoom reference; the report's "Ref source" column then says `hand-corrected`.

## WSL fallback

Not needed on the reference machine (meeteval builds natively with the `CL` flag above) and not exercised there, but if meeteval or pyannote.metrics ever fails to install on Windows, score under WSL Ubuntu with a separate environment. meeteval is source-only, so WSL needs a C++ compiler (`sudo apt install build-essential`; the reference machine's Ubuntu has uv and Python 3.12 but no compiler). Transcription stays on Windows (it needs the CUDA runtime and diarist-cli.exe); WSL only recomputes metrics from the cached runs. Windows paths in `sessions.toml` are translated to `/mnt/c/...` automatically.

```sh
# Windows: transcribe and cache
uv run python -I run.py --config nemotron35 --sessions all --transcribe-only
# WSL Ubuntu
sudo apt install build-essential
curl -LsSf https://astral.sh/uv/install.sh | sh     # if uv is missing
cd /mnt/c/Users/<you>/claude-ground/diarist/tools/eval
UV_PROJECT_ENVIRONMENT=.venv-wsl uv run python -I run.py --config nemotron35 --sessions all --metrics-only
```

The report header then still reads the run metadata written on Windows.
