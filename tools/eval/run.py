"""Run diarist-cli over the eval sessions, score against references, write the
results table to docs/eval/<yyyy-mm-dd>-<config>.md.

  uv run python -I run.py --config nemotron35 --sessions aug2,aug9,seplog,ami
  uv run python -I run.py --config nemotron35 --sessions all
  uv run python -I run.py --config nemotron35 --sessions all --metrics-only
  uv run python -I run.py --config nemotron35 --export-for-correction aug2

Per session: the audio is converted once to 16 kHz mono WAV (.work/wav), then
`diarist-cli transcribe --rttm` runs into the config's scratch data root
(.work/data/<config>); the transcript is exported as JSON and RTTM, and the
standalone diarizer RTTM is copied next to it (.work/runs/<config>/<session>).

A finished run is stored per (session, config) with its identity (identity.py:
the audio, runtime, diarist-cli, model, settings, environment and device it was
made with), and stays where it is: .work/runs/<config>/<session>/<run>. A plain
run reuses the stored one whose identity a transcription now would have, and
otherwise logs the fields that differ and transcribes. It stops before the GPU
when a field cannot be read, or when all there is to compare is a run from
before identities. --force always transcribes. --metrics-only never does: it
rescores whatever is stored, and the report says so. A stored run is never
reported as a speed measurement.

References: data/eval/refs/<session>/ref.seglst.jsonl (hand-corrected, plus
optional ref.rttm) takes precedence; otherwise Zoom sessions are converted
from transcript.vtt and AMI uses its word-level manual annotation and RTTM.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import time
import tomllib
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import (  # noqa: E402
    BIN,
    CUE_TIMING_NOTE,
    DOCS_EVAL,
    EVAL_DIR,
    GROUP_ORDER,
    NORMALIZER_NAME,
    PUBLIC_GROUPS,
    REFS_OVERRIDE,
    REPO,
    RttmRow,
    WORK,
    Session,
    lang_base,
    load_sessions,
    multilingual_tokens,
    normalizer_name,
    read_rttm,
    read_seglst,
    seglst_to_rttm,
    sha256_file,
    write_jsonl,
)
import gpu  # noqa: E402
import identity as I  # noqa: E402
import metrics as M  # noqa: E402
import zoom_vtt_to_ref  # noqa: E402

CLI = Path(os.environ.get("DIARIST_EVAL_CLI", BIN / "diarist-cli.exe"))
ENGINE_DIR = Path(
    os.environ.get(
        "DIARIST_EVAL_ENGINE_DIR", REPO / "engine" / "nemo-speech" / "nemo-speech-0.2.0-windows-x86_64-cuda"
    )
)
MODELS_DIR = Path(os.environ.get("DIARIST_EVAL_MODELS_DIR", REPO / "models"))
RUN_SCHEMA = I.RUN_SCHEMA
GPU_IDLE_MIB = int(os.environ.get("DIARIST_EVAL_GPU_IDLE_MIB", gpu.DEFAULT_IDLE_MIB))


def log(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


def manifest(name: str) -> list[dict]:
    return json.loads((REPO / "manifests" / f"{name}.json").read_text(encoding="utf-8"))


# --------------------------------------------------------------------------
# Audio and diarist-cli


def probe(path: Path) -> dict:
    out = subprocess.run(
        [
            "ffprobe", "-v", "error", "-select_streams", "a:0",
            "-show_entries", "stream=codec_name,sample_rate,channels:format=duration",
            "-of", "json", str(path),
        ],
        check=True, capture_output=True, text=True,
    ).stdout
    j = json.loads(out)
    st = (j.get("streams") or [{}])[0]
    return {
        "codec": st.get("codec_name"),
        "rate": int(st.get("sample_rate", 0) or 0),
        "channels": int(st.get("channels", 0) or 0),
        "duration": float(j.get("format", {}).get("duration", 0) or 0),
    }


def wav_for(s: Session) -> tuple[Path, float]:
    if not s.audio.is_file():
        raise SystemExit(f"[{s.id}] {s.audio} not found (--metrics-only rescores a stored run without the audio)")
    info = probe(s.audio)
    if info["codec"] == "pcm_s16le" and info["rate"] == 16000 and info["channels"] == 1:
        return s.audio, info["duration"]
    # Named after the content it is made from: file times cannot tell that a
    # session now points at another, older recording.
    wav = WORK / "wav" / f"{s.id}-{I.file_sha256(s.audio)[:12]}.wav"
    if not wav.is_file():
        wav.parent.mkdir(parents=True, exist_ok=True)
        tmp = wav.with_suffix(f".{os.getpid()}.tmp.wav")
        log(f"[{s.id}] ffmpeg -> 16 kHz mono WAV")
        subprocess.run(
            ["ffmpeg", "-nostdin", "-v", "error", "-y", "-i", str(s.audio), "-vn",
             "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", str(tmp)],
            check=True,
        )
        tmp.replace(wav)
    return wav, probe(wav)["duration"]


def cli(data: Path, *args: str, capture: bool = True) -> subprocess.CompletedProcess:
    cmd = [str(CLI), "--data-dir", str(data), "--models-dir", str(MODELS_DIR), "--engine-dir", str(ENGINE_DIR), *args]
    p = subprocess.run(cmd, capture_output=capture, text=True, encoding="utf-8", errors="replace")
    if p.returncode != 0:
        raise RuntimeError(f"diarist-cli {' '.join(args[:2])} failed ({p.returncode}): {(p.stderr or '')[-2000:]}")
    return p


def punctuation_of(cfg: dict) -> bool:
    """configs.toml `punctuation = true`: the config's data root punctuates
    (transcript.punctuation = auto); every other root runs with it off, so
    the accuracy tables keep measuring the speech model and the diarizer
    (docs/plans/16 section 3.5)."""
    return bool(cfg.get("punctuation", False))


def punctuation_model(cfg: dict) -> str:
    """The punctuation model a `punctuation = true` config selects: its
    `punctuation_model` key, else the manifest's required punctuation entry."""
    if cfg.get("punctuation_model"):
        return str(cfg["punctuation_model"])
    for m in manifest("models"):
        if m.get("role") == "punctuation" and m.get("required"):
            return m["name"]
    raise SystemExit("punctuation = true, but manifests/models.json has no required punctuation model")


def collapse_loops_of(cfg: dict) -> bool:
    """configs.toml `collapse_loops`: the repeated-token loop collapse
    (transcript.collapse_loops, docs/plans/16 section 12.3) in the config's
    data root. On unless a config says `collapse_loops = false`, as in the
    app, so the tables measure what users get."""
    return bool(cfg.get("collapse_loops", True))


def audio_shift_ms(cfg: dict) -> int:
    """configs.toml `audio_shift_ms` (docs/plans/18 section 3.5, the phase
    control): a positive value prepends that much digital silence to the
    16 kHz WAV, a negative one trims that much from its start. score() moves
    the hypothesis times back by the same amount, so the reference timeline,
    the scored region and the gaps are those of the unmodified audio."""
    return int(cfg.get("audio_shift_ms") or 0)


def audio_peak_dbfs(cfg: dict) -> float | None:
    """configs.toml `audio_peak_dbfs` (docs/plans/18 section 3.5, the input
    gain report): the WAV is scaled so that its largest sample over the whole
    file sits at this level (dBFS, full scale 32768)."""
    v = cfg.get("audio_peak_dbfs")
    return None if v is None else float(v)


def prepare_audio(wav: Path, rid: str, cfg: dict) -> tuple[Path, float, dict]:
    """The config's audio_shift_ms / audio_peak_dbfs applied to a 16 kHz mono
    16-bit WAV, written once to .work/wav/<rid>-<hash of the samples>.<variant>.wav. Returns the
    WAV to transcribe, its duration and what was done (for run.json); the
    unmodified WAV comes back unchanged when the config asks for neither."""
    import wave

    import numpy as np

    shift, peak = audio_shift_ms(cfg), audio_peak_dbfs(cfg)
    if not shift and peak is None:
        return wav, probe(wav)["duration"], {}
    with wave.open(str(wav), "rb") as w:
        if (w.getnchannels(), w.getsampwidth(), w.getframerate()) != (1, 2, 16000):
            raise SystemExit(f"{wav}: prepare_audio needs a 16 kHz mono 16-bit WAV")
        x = np.frombuffer(w.readframes(w.getnframes()), dtype="<i2")
    info: dict = {"audio_source_sha256": sha256_file(wav)}
    n = round(abs(shift) * 16000 / 1000)
    if shift > 0:
        x = np.concatenate([np.zeros(n, dtype="<i2"), x])
    elif shift < 0:
        x = x[n:]
    tag = f"shift{shift:+d}ms" if shift else ""
    if peak is not None:
        top = int(np.abs(x.astype(np.int32)).max())
        gain = (32768.0 * 10 ** (peak / 20)) / top if top else 1.0
        x = np.clip(np.round(x.astype(np.float64) * gain), -32768, 32767).astype("<i2")
        info["audio_gain_db"] = round(20 * math.log10(gain), 2)
        tag += f"peak{peak:g}dB"
    out = WORK / "wav" / f"{rid}-{I.audio_sha256(wav)[:12]}.{tag}.wav"
    if not out.is_file():
        out.parent.mkdir(parents=True, exist_ok=True)
        tmp = out.with_suffix(f".{os.getpid()}.tmp.wav")
        with wave.open(str(tmp), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(x.tobytes())
        tmp.replace(out)
    info["audio_sha256"] = sha256_file(out)
    return out, len(x) / 16000.0, info


def set_setting(data: Path, key: str, value: str) -> None:
    """Writes one setting into the data root's database, as the app's
    Settings would (diarist-cli has no settings verb)."""
    import sqlite3

    con = sqlite3.connect(data / "diarist.db")
    try:
        con.execute(
            "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (key, value),
        )
        con.commit()
    finally:
        con.close()


def run_loops(data: Path, meeting_id: int) -> dict | None:
    """`engine_info.loops` of the meeting's current run in the data root
    (counts only), or None when the diarist-cli build has no loop collapse."""
    import sqlite3

    con = sqlite3.connect(data / "diarist.db")
    try:
        row = con.execute(
            "SELECT r.engine_info FROM meetings m JOIN transcript_runs r ON r.id = m.current_run_id WHERE m.id = ?",
            (meeting_id,),
        ).fetchone()
    finally:
        con.close()
    loops = json.loads(row[0]).get("loops") if row and row[0] else None
    return loops if isinstance(loops, dict) else None


def prepare_data_root(config: str, cfg: dict) -> Path:
    data = WORK / "data" / config
    data.mkdir(parents=True, exist_ok=True)
    # Every time: diarist-cli runs the engine and model files its data root has
    # stored, and --engine-dir and --models-dir only tell `models scan` where to
    # look. Without a scan an existing root keeps running the old package.
    cli(data, "models", "scan")
    cli(data, "models", "select", "asr", cfg["asr"])
    cli(data, "models", "select", "diarizer", cfg["diarizer"])
    if punctuation_of(cfg):
        # Fails when the model is not in the models folder: a punctuation
        # config must never silently run without punctuation.
        cli(data, "models", "select", "punctuation", punctuation_model(cfg))
    set_setting(data, "transcript.punctuation", "auto" if punctuation_of(cfg) else "off")
    set_setting(data, "transcript.collapse_loops", "on" if collapse_loops_of(cfg) else "off")
    return data


def session_dir(config: str, sid: str) -> Path:
    return WORK / "runs" / config / sid


def run_dir(config: str, sid: str) -> Path:
    """The folder of the current run of (session, config)."""
    return I.current(session_dir(config, sid))


def session_language(s: Session, cfg: dict) -> str:
    """The language passed to diarist-cli: the session's own (public
    non-English sets), else the config's."""
    return s.language or cfg["language"]


def asr_covers(cfg: dict, lang: str) -> bool:
    """False when the config's ASR is an English-only model and the session
    is in another language (manifests/models.json `languages`)."""
    m = next((x for x in manifest("models") if x["name"] == cfg["asr"]), None)
    langs = (m or {}).get("languages") or ["multi"]
    return "multi" in langs or lang_base(lang) in {lang_base(x) for x in langs}


# --------------------------------------------------------------------------
# Stored runs


def expected_identity(config: str, cfg: dict, wav: Path, lang: str, *, diarize: bool = True,
                      diar_pass: bool = True) -> tuple[dict, dict]:
    """(identity, info) a transcription of `wav` would have now; see
    identity.py. Runs the package's doctor once per process."""
    args = list(cfg.get("engine_args") or [])
    for a in args:  # diarist-cli would go on reporting the package's device
        if a.split("=", 1)[0] in ("--device", "--backend"):
            raise SystemExit(f"engine_args cannot set {a}: the device follows the package in DIARIST_EVAL_ENGINE_DIR")
    if not CLI.is_file():
        raise SystemExit(f"{CLI} missing: build diarist-cli once and copy it there (README), "
                         "or rescore stored runs with --metrics-only")
    runtime, device, unknown, runtime_info = I.runtime_identity(ENGINE_DIR, manifest("engine"))
    models: dict = {}
    info: dict = {"runtime": runtime_info, "cli": str(CLI), "wav": str(wav), "models": {}}
    for role, name in (
        ("asr", cfg["asr"]),
        ("diarizer", cfg["diarizer"] if diarize else None),
        ("punctuation", punctuation_model(cfg) if punctuation_of(cfg) else None),
    ):
        models[role] = None
        if name is not None:
            models[role], why, info["models"][role] = I.model_identity(role, name, MODELS_DIR, manifest("models"))
            unknown |= why
    return {
        "version": I.VERSION,
        "audio": {"sha256": I.audio_sha256(wav), "shift_ms": audio_shift_ms(cfg), "peak_dbfs": audio_peak_dbfs(cfg)},
        "runtime": runtime,
        "device": device,
        "cli": {"sha256": I.file_sha256(CLI)},
        "models": models,
        "settings": {
            "language": lang,
            "engine_args": [I.with_content(a) for a in args],
            "punctuation": punctuation_of(cfg),
            "collapse_loops": collapse_loops_of(cfg),
            "diarize": diarize,
            "diar_pass": diarize and diar_pass,
        },
        "data_root": I.data_root_state(WORK / "data" / config),
        "environment": I.environment(),
        "unknown": unknown,
    }, info


def settings_differences(meta: dict, cfg: dict, lang: str | None) -> list[tuple[str, object, object]]:
    """The settings of a stored run that are not the config's now, as (field,
    stored, now). All that can be told of a run without an identity."""
    # A run made before the loop collapse existed has no `collapse_loops`:
    # its words were not collapsed.
    pairs = {
        "asr": (meta.get("asr"), cfg.get("asr")),
        "diarizer": (meta.get("diarizer"), cfg.get("diarizer")),
        "language": (meta.get("language"), lang or cfg.get("language")),
        "engine_args": (list(meta.get("engine_args") or []), list(cfg.get("engine_args") or [])),
        "punctuation": (bool(meta.get("punctuation", False)), punctuation_of(cfg)),
        "collapse_loops": (bool(meta.get("collapse_loops", False)), collapse_loops_of(cfg)),
        # Replayed configs (gapfill.py, docs/plans/18 section 3.3): the source
        # model of the words and the fill, as in configs.toml.
        "replay": (meta.get("replay") or None, cfg.get("replay") or None),
        "gap_fill": (meta.get("gap_fill") or None, cfg.get("gap_fill") or None),
        "audio_shift_ms": (int(meta.get("audio_shift_ms") or 0), audio_shift_ms(cfg)),
        "audio_peak_dbfs": (meta.get("audio_peak_dbfs"), audio_peak_dbfs(cfg)),
    }
    return [(k, a, b) for k, (a, b) in pairs.items() if a != b]


def reuse_diff(stored: dict, want: dict) -> list[tuple[str, object, object]]:
    """identity.diff(), one way about the standalone diarize pass: it runs
    after the transcript is built and never feeds it, so a run that has it also
    serves a request without it, but not the other way round."""
    return [d for d in I.diff(stored, want) if d != ("settings.diar_pass", True, False)]


def cached(config: str, sid: str, cfg: dict, lang: str | None = None, want: dict | None = None) -> dict | None:
    """The stored run of (session, config) that a transcription now would only
    repeat: one whose identity is `want` (expected_identity). None, with the
    reason logged, when there is none. Stops when `want` has an unknown field,
    since nothing can be compared then. A replayed config (gapfill.py) is never
    transcribed, so its settings alone decide on its current run; its own
    identity check is gapfill.py's."""
    runs = I.stored_runs(session_dir(config, sid))
    if cfg.get("replay"):
        differs = settings_differences(runs[0], cfg, lang) if runs else []
        if differs:
            log(f"[{sid}] stored replay not used, run gapfill.py again: {I.explain(differs)}")
        return {**runs[0], "inference": {"fresh": False, "checked": False, "differs": []}} if runs and not differs else None
    if want["unknown"]:
        raise SystemExit(
            f"[{sid}] cannot tell whether a stored run may be used again: "
            + "; ".join(f"{k} is unknown ({why})" for k, why in want["unknown"].items())
            + ". Nothing was transcribed. Try again if that was a passing failure; --force transcribes without knowing "
            "it, --metrics-only scores what is stored"
        )
    differs = [(m, reuse_diff(m["identity"], want)) for m in runs if m.get("identity")]
    for m, why in differs:
        if not why:
            I.note_newer(m, runs)
            return {**m, "inference": {"fresh": False, "checked": True, "differs": []}}
    if differs:
        m, why = differs[0]
        log(f"[{sid}] stored run of {I.made_on(m)} not used: {I.explain(why)}")
    return None


def rescored(config: str, sid: str, cfg: dict, lang: str | None, before: str | None = None) -> dict | None:
    """--metrics-only: the current stored run, or the newest finished before
    `before`, whatever it was made with, marked with the settings that are not
    the config's any more. The runtime, models and audio are not looked at, so
    this works without them (WSL). A replayed config with other settings is
    refused: replaying it needs no GPU."""
    if cfg.get("replay"):
        return cached(config, sid, cfg, lang)
    runs = I.stored_runs(session_dir(config, sid))
    meta = max((m for m in runs if I.finished(m) < before), key=I.finished, default=None) if before else next(iter(runs), None)
    if meta is None:
        return None
    I.note_newer(meta, runs)
    differs = settings_differences(meta, cfg, lang)
    if differs:
        log(f"[{sid}] rescoring a run made with other settings: {I.explain(differs)}")
    return {**meta, "inference": {"fresh": False, "checked": False, "differs": differs}}


def runs_for(
    jobs: list[tuple[Session, str]], config: str, cfg: dict, *, force: bool, metrics_only: bool, command,
    before: str | None = None, diarize: bool = True, diar_pass: bool = True,
) -> tuple[dict[str, dict], list[Session]]:
    """({session id: its run}, [sessions whose transcription failed]) for
    (session, language) jobs. Every stored run is looked at before the first
    transcription, so that a plain run stops, or says how much it is about to
    do and why, before the GPU works. command(sessions) is the command line
    that transcribes just those, whatever is stored."""
    metas: dict[str, dict | None] = {}
    todo, left = [], []
    for s, lang in jobs:
        if not asr_covers(cfg, s.language or lang):
            log(f"[{s.id}] skipped: {cfg['asr']} does not cover language {s.language or lang}")
            continue
        if metrics_only:
            metas[s.id] = rescored(config, s.id, cfg, lang, before)
            if metas[s.id] is None:
                log(f"[{s.id}] no stored run for {config}{f' from before {before}' if before else ''}; skipped")
            continue
        audio = prepare_audio(wav_for(s)[0], s.id, cfg)
        want, info = expected_identity(config, cfg, audio[0], lang, diarize=diarize, diar_pass=diar_pass)
        metas[s.id] = None if force else cached(config, s.id, cfg, lang, want)
        if metas[s.id] is None:
            todo.append((s, lang, audio, want, info))
        else:
            I.select(metas[s.id]["dir"])
    minutes = sum(audio[1] for _, _, audio, *_ in todo) / 60
    if todo and not force:
        stored = {s.id: I.stored_runs(session_dir(config, s.id)) for s, *_ in todo}
        old = {sid: runs[0] for sid, runs in stored.items() if runs and not any(m.get("identity") for m in runs)}
        if old:
            wall, length = (sum(m.get(k) or 0 for m in old.values()) for k in ("wall_s", "audio_s"))
            took = f", about {minutes * wall / length:.0f} min of GPU time at the speed of those runs" if wall and length else ""
            raise SystemExit(
                f"{len(old)} of the {len(todo)} sessions to transcribe have only a run from before run.json recorded what it "
                f"was made with ({', '.join(old)}), so nothing shows whether it still holds. Nothing was transcribed. "
                f"--metrics-only scores the stored runs as they are. To transcribe all {len(todo)}, {minutes:.0f} min of "
                f"audio{took}: {command([s for s, *_ in todo])}\nThe stored runs stay: --metrics-only --before <date> scores "
                "them again"
            )
    if todo:
        log(f"{len(todo)} of {len(metas)} sessions to transcribe, {minutes:.0f} min of audio "
            f"({len(metas) - len(todo)} stored runs reused)")
        for field, why in {k: why for *_, want, _ in todo for k, why in want["unknown"].items()}.items():
            log(f"these runs will not be reused later: {field} is unknown ({why})")
        data = prepare_data_root(config, cfg)
        left = [s for s, *_ in todo]
        try:
            for s, lang, audio, want, info in todo:
                try:
                    metas[s.id] = transcribe(s, config, cfg, data, lang, audio, want, info, diarize=diarize, diar_pass=diar_pass)
                    left.remove(s)
                except Exception as e:  # one session's trouble
                    log(f"[{s.id}] FAILED, not stored: {type(e).__name__}: {e}")
        except BaseException:
            # Ctrl-C, a GPU that stays busy, or a run that was not what was
            # asked for: the next ones would be wrong too.
            log(still_to_do(left, force, command))
            raise
    return {sid: m for sid, m in metas.items() if m is not None}, left


def still_to_do(left: list[Session], force: bool, command) -> str:
    """A plain run would find the older runs of a forced one's missing sessions."""
    return f"not transcribed: {', '.join(s.id for s in left)}. " + (
        f"To do only those: {command(left)}\nThen the first command without --force reports on all of them"
        if force else "The same command again does only those")


def engine_arg_flags(cfg: dict) -> list[str]:
    """configs.toml `engine_args` -> `--engine-arg=<flag>` per item (diarist-cli
    appends them verbatim to `nemo-speech transcribe`; the standalone
    `diarize` pass of `--rttm` does not get them)."""
    return [f"--engine-arg={a}" for a in cfg.get("engine_args") or []]


def birth_time(path: Path) -> float | None:
    try:
        st = path.stat()
    except OSError:
        return None
    return getattr(st, "st_birthtime", None) or st.st_ctime


def phase_times(audio_dir: Path) -> dict:
    """Unix times of the engine steps, from the files diarist-core leaves in
    the meeting's audio folder: engine.log is created when the first engine
    command starts, source.words.json is written when `transcribe` ends and
    diarization.rttm when the standalone `diarize` pass ends."""
    out = {"engine_start": birth_time(audio_dir / "engine.log")}
    for key, name in (("transcribe_end", "source.words.json"), ("diarize_end", "diarization.rttm")):
        try:
            out[key] = (audio_dir / name).stat().st_mtime
        except OSError:
            out[key] = None
    return out


def transcribe(
    s: Session, config: str, cfg: dict, data: Path, lang: str, audio: tuple[Path, float, dict], identity: dict, info: dict,
    *, diarize: bool = True, diar_pass: bool = True,
) -> dict:
    """One diarist-cli transcribe of `audio` (prepare_audio) into a new folder
    of runs/<config>/<session id>, with wall time per engine step and
    peak VRAM (nvidia-smi delta) per step. It is stored only when it ran with
    `identity` (expected_identity). diar_pass=False leaves out the
    standalone diarize pass of `--rttm`: it runs after the transcript is built
    and never feeds it (crates/core/src/pipeline/import.rs step 3), so words,
    tags and the transcribe step are the same."""
    rid = s.id
    d = I.new_run(session_dir(config, rid))
    wav, duration, prep = audio
    log(f"[{rid}] diarist-cli transcribe ({duration / 60:.1f} min, config {config}, language {lang}, "
        f"{ENGINE_DIR.name}, {identity['device']['device']})")
    gpu.wait_idle(GPU_IDLE_MIB)
    args = ["transcribe", str(wav), "--language", lang, "--title", rid]
    args += (["--rttm"] if diar_pass else []) if diarize else ["--no-diarize"]
    args += ["--out", str(d / "transcript.json"), "--format", "json", *engine_arg_flags(cfg)]
    t_start = time.time()
    t0 = time.perf_counter()
    with gpu.Sampler() as mon:
        p = cli(data, *args)
    wall = time.perf_counter() - t0
    m = re.search(r"^meeting (\d+) \((\w+)\)", p.stdout, re.M)
    if not m:
        raise RuntimeError(f"cannot find the meeting id in diarist-cli output:\n{p.stdout}")
    mid, uid = m.group(1), m.group(2)
    if diarize:
        cli(data, "export", mid, "--format", "rttm", "--out", str(d / "hyp.rttm"))
    audio_dir = data / "audio" / uid
    for name, dest in (
        ("diarization.rttm", "diarizer.rttm"),
        ("diarization.json", "diarizer.json"),
        ("engine.log", "engine.log"),
        ("source.words.json", "engine.words.json"),
    ):
        if (audio_dir / name).is_file():
            shutil.copyfile(audio_dir / name, d / dest)
    # diarist-cli's stderr line: `engine <v> | asr <file> | diarizer <file>`; since
    # beta.2 also `| device <d>` after the engine (`<d> (--device)` when overridden)
    # and `| lookahead <n> | diar preset <name>`, then `| engine args ...`.
    eng = re.search(
        r"^engine (?P<engine>\S+)(?: \| device (?P<device>.+?))? \| asr (?P<asr>.+?) \| diarizer (?P<diar>.+?)"
        r"(?: \| lookahead (?P<lookahead>.+?))?(?: \| diar preset (?P<preset>.+?))?"
        r"(?: \| engine args .*)?\s*$",
        p.stderr,
        re.M,
    )
    reported = eng["device"].removesuffix(" (--device)") if eng and eng["device"] else None
    now, _ = expected_identity(config, cfg, wav, lang, diarize=diarize, diar_pass=diar_pass)
    problems = check_run(d, identity, now, reported)
    if problems:
        raise SystemExit(f"[{rid}] this was not the run that was asked for, so it is not stored (its files are in {d}): "
                         + "; ".join(problems))
    novram = I.vram_note(identity["device"], identity["runtime"]["backend"])
    ph = phase_times(audio_dir)
    t_asr0, t_asr1, t_dia1 = ph["engine_start"] or t_start, ph["transcribe_end"], ph["diarize_end"]
    loops = run_loops(data, int(mid))
    if collapse_loops_of(cfg) and loops is None:
        log(f"[{rid}] warning: this diarist-cli build has no loop collapse (no engine_info.loops); rebuild it")
    meta = {
        "schema": RUN_SCHEMA,
        "status": "ok",
        "session": s.id,
        "config": config,
        "meeting_id": int(mid),
        "meeting_uid": uid,
        "wall_s": round(wall, 1),
        # nemo-speech transcribe alone (model load, warmup and decoding), from
        # engine.log creation to source.words.json; the rest of wall_s is the
        # audio decode, the standalone diarize pass and the database import.
        "asr_wall_s": round(t_asr1 - t_asr0, 1) if t_asr1 else None,
        "diarize_wall_s": round(t_dia1 - t_asr1, 1) if (t_dia1 and t_asr1) else None,
        "vram_base_mib": None if novram else mon.base,
        "vram_peak_delta_mib": None if novram else mon.peak_delta(),
        "vram_asr_peak_delta_mib": mon.peak_delta(t_asr0, t_asr1) if t_asr1 and not novram else None,
        "vram_diarize_peak_delta_mib": mon.peak_delta(t_asr1, t_dia1) if (t_asr1 and t_dia1 and not novram) else None,
        "vram_not_measured": novram,
        "audio_s": round(duration, 3),
        "language": lang,
        "asr": cfg["asr"],
        "diarizer": cfg["diarizer"],
        "engine_args": list(cfg.get("engine_args") or []),
        "punctuation": punctuation_of(cfg),
        # transcript.collapse_loops in the data root, and what the run's
        # engine_info.loops counted (None from a build without the collapse).
        "collapse_loops": collapse_loops_of(cfg),
        "loops": {k: loops.get(k) for k in ("applied", "runs", "words_removed")} if loops else None,
        "diar_pass": bool(diarize and diar_pass),
        # Prepared audio (docs/plans/18 section 3.5): the shift and peak the
        # config asked for, the gain applied and both WAVs' SHA-256.
        "audio_shift_ms": audio_shift_ms(cfg),
        "audio_peak_dbfs": audio_peak_dbfs(cfg),
        **prep,
        "engine_version": eng["engine"] if eng else None,
        "asr_file": eng["asr"] if eng else None,
        "diarizer_file": eng["diar"] if eng else None,
        # What the CLI says it passed (its run's EngineInfo); None from older builds.
        "device": reported,
        "right_context": eng["lookahead"] if eng else None,
        "diar_preset": eng["preset"] if eng else None,
        "cli_sha256": identity["cli"]["sha256"],
        "identity": identity,
        "identity_info": info,
        "finished": dt.datetime.now().isoformat(timespec="seconds"),
        "cli_stdout": [ln for ln in p.stdout.splitlines() if not ln.strip().startswith("title")],
    }
    I.finish_run(d, meta)
    asr_rt = f", transcribe step {meta['asr_wall_s']} s" if meta["asr_wall_s"] else ""
    log(
        f"[{rid}] done in {wall:.0f} s ({duration / max(wall, 1e-9):.1f}x real time{asr_rt}; "
        f"peak VRAM delta {meta['vram_peak_delta_mib']} MiB)"
    )
    # `inference` is in memory only: the next invocation reads this run.json as a stored run.
    return {**meta, "dir": d, "inference": {"fresh": True, "checked": True, "differs": []}}


def check_run(d: Path, identity: dict, now: dict, reported: str | None) -> list[str]:
    """What shows that the run in folder d was not made with `identity`: the
    command lines in its engine.log, the device diarist-cli reported, and what
    is different `now`. Without a logged command line nothing proves the
    run, and it is marked so that it is never reused."""
    try:
        commands = I.logged_commands((d / "engine.log").read_text(encoding="utf-8", errors="replace"))
    except OSError:
        commands = []
    problems = I.ran_otherwise(commands, identity)
    if not any("transcribe" in c[1:2] for c in commands):
        identity["unknown"]["run.commands"] = "engine.log has no transcribe command line"
    wanted = identity["device"]["device"]
    if reported and reported != wanted:
        problems.append(f"device: diarist-cli reports {reported}, {ENGINE_DIR.name} implies {wanted}")
    changed = I.diff({**identity, "unknown": {}}, {**now, "unknown": {}})
    if changed:
        problems.append(f"changed since the stored runs were looked at: {I.explain(changed)}")
    return problems


# --------------------------------------------------------------------------
# References


def load_reference(s: Session) -> tuple[list[dict], list, str]:
    """Returns (SegLST rows, RTTM rows, source description)."""
    over = REFS_OVERRIDE / s.id
    if (over / "ref.seglst.jsonl").is_file():
        segs = read_seglst(over / "ref.seglst.jsonl")
        rttm = read_rttm(over / "ref.rttm") if (over / "ref.rttm").is_file() else seglst_to_rttm(segs, s.id)
        return segs, rttm, "hand-corrected"
    if s.kind == "zoom":
        out = WORK / "refs"
        zoom_vtt_to_ref.convert(s.vtt, s.id, out)
        return read_seglst(out / f"{s.id}.ref.seglst.jsonl"), read_rttm(out / f"{s.id}.ref.rttm"), "zoom-cue"
    if s.kind in ("ami", "ref"):
        # Prebuilt SegLST + RTTM: AMI ES2002a (ami_fetch.py) and the public sets
        # (the *_fetch.py scripts listed in docs/05 "Extend"), which name their
        # reference type in `ref_source`.
        if not (s.ref_seglst and s.ref_seglst.is_file()):
            hint = "ami_fetch.py" if s.kind == "ami" else f"the fetch script of set {s.extra.get('set', '?')}"
            raise SystemExit(f"{s.ref_seglst} missing: run `uv run python -I {hint}`")
        return read_seglst(s.ref_seglst), read_rttm(s.ref_rttm), s.extra.get("ref_source", "ami-word")
    raise SystemExit(f"session {s.id}: unknown kind {s.kind!r}")


# --------------------------------------------------------------------------
# Scoring


def scored_region(s: Session, ref_segs: list[dict], duration: float | None) -> tuple[float, float] | None:
    """sessions.toml `uem`: "ref" (annotated span, 1 s margin) or [start, end] seconds."""
    u = s.extra.get("uem")
    if u == "ref":
        a = min(float(r["start_time"]) for r in ref_segs)
        b = max(float(r["end_time"]) for r in ref_segs)
        return max(0.0, a - 1.0), min(duration or b + 1.0, b + 1.0)
    if isinstance(u, list) and len(u) == 2:
        return float(u[0]), float(u[1])
    return None


def score(s: Session, meta: dict) -> dict:
    d = meta["dir"]
    ref_segs, ref_rttm, ref_src = load_reference(s)
    doc = json.loads((d / "transcript.json").read_text(encoding="utf-8"))
    hyp_segs, hyp_words = M.hyp_from_export(doc, s.id)
    hyp_rttm = read_rttm(d / "hyp.rttm")
    duration = meta.get("audio_s")
    # A shifted input (audio_shift_ms): hypothesis times back on the
    # unmodified audio's timeline, before anything is scored or written.
    shift_s = int(meta.get("audio_shift_ms") or 0) / 1000.0
    if shift_s:
        for r in (*hyp_segs, *hyp_words):
            r["start_time"] = round(r["start_time"] - shift_s, 3)
            r["end_time"] = round(r["end_time"] - shift_s, 3)
        hyp_rttm = [RttmRow(r.rec, r.start - shift_s, r.dur, r.speaker) for r in hyp_rttm]
        duration = round(duration - shift_s, 3) if duration else duration
    write_jsonl(d / "hyp.seglst.jsonl", hyp_segs)
    region = scored_region(s, ref_segs, duration)
    lang = meta.get("language") or s.language
    t0 = time.perf_counter()
    res = M.meeting_metrics(ref_segs, ref_rttm, hyp_segs, hyp_words, hyp_rttm, duration, s.id, region, lang)
    # `diar_pass` false: a diarizer.rttm in the folder is an older run's (runs
    # used to be overwritten file by file).
    if (d / "diarizer.rttm").is_file() and meta.get("diar_pass") is not False:
        diar = [RttmRow(r.rec, r.start - shift_s, r.dur, r.speaker) for r in read_rttm(d / "diarizer.rttm")]
        raw = M.diarization_metrics(ref_rttm, diar, duration, region)
        res.update({f"diar_{k}": v for k, v in raw.items()})
    res.update(
        session=s.id,
        label=s.label,
        group=s.group,
        ref_source=ref_src,
        language=lang,
        normalizer=normalizer_name(lang),
        region=region,
        audio_s=duration,
        wall_s=meta.get("wall_s"),
        asr_wall_s=meta.get("asr_wall_s"),
        vram_peak_delta_mib=meta.get("vram_peak_delta_mib"),
        vram_asr_peak_delta_mib=meta.get("vram_asr_peak_delta_mib"),
        # When the words and the times above were made.
        inference_finished=meta.get("finished"),
        score_s=round(time.perf_counter() - t0, 1),
    )
    (d / "metrics.json").write_text(json.dumps(res, indent=2, default=str) + "\n", encoding="utf-8")
    return res


# --------------------------------------------------------------------------
# Report


def pct(x) -> str:
    return "–" if x is None or (isinstance(x, float) and math.isnan(x)) else f"{100 * x:.1f}"


def signed(x) -> str:
    return "–" if x is None else f"{x:+d}"


def model_line(meta: dict, role: str) -> str:
    """A model as the run had it: its manifest entry and the SHA-256 of the
    file, or that nobody hashed it."""
    name = meta.get(role)
    m = next((x for x in manifest("models") if x["name"] == name), None)
    where = f" `{m['repo']}` rev `{m['revision'][:12]}`" if m else " (not in manifests/models.json)"
    sha = (((meta.get("identity") or {}).get("models") or {}).get(role) or {}).get("sha256")
    if not sha:
        return f"{name}{where}, file not hashed when it ran"
    pin = "" if not m else ", the manifest's file" if sha == m["sha256"] else f", NOT the manifest's `{m['sha256'][:16]}`"
    return f"{name}{where} sha256 `{sha[:16]}`{pin}"


def engine_commands(config: str, metas: dict[str, dict]) -> list[str]:
    """The nemo-speech command lines diarist-core ran, from the runs'
    engine.log files, with paths reduced to placeholders."""
    cmds: list[str] = []
    for meta in metas.values():
        log_path = meta["dir"] / "engine.log"
        if not log_path.is_file():
            src = WORK / "data" / config / "audio" / str(meta.get("meeting_uid")) / "engine.log"
            if src.is_file():
                shutil.copyfile(src, log_path)
        if not log_path.is_file():
            continue
        for _, *args in I.logged_commands(log_path.read_text(encoding="utf-8", errors="replace")):
            out = []
            for a in args:
                low = a.lower()
                if low.endswith(".wav"):
                    a = "<wav>"
                elif low.endswith(".gguf"):
                    a = "<" + re.split(r"[\\/]", a)[-1] + ">"
                elif low.endswith((".json", ".rttm")):
                    a = "<out>"
                out.append(a)
            cmd = "nemo-speech " + " ".join(out)
            if cmd not in cmds:
                cmds.append(cmd)
    return cmds


def per_run(metas: dict[str, dict], names: dict[str, str], fn) -> str:
    """fn(meta) of the runs behind a report: one value when they agree, else
    each value with its sessions. (A value one run did not record is listed
    apart; it need not be another one.)"""
    groups: dict[str, list[str]] = {}
    for sid, m in metas.items():
        groups.setdefault(fn(m), []).append(names.get(sid, sid))
    if len(groups) == 1:
        return next(iter(groups))
    return "by run: " + "; ".join(f"{v} ({', '.join(who)})" for v, who in groups.items())


def inference_lines(metas: dict[str, dict], names: dict[str, str], failed: list[str]) -> list[str]:
    """Where a report's words come from: how many sessions were transcribed for
    it, the dates of the others, how far those were checked, and every runtime
    and device involved."""
    stored = {sid: m for sid, m in metas.items() if not m["inference"]["fresh"]}
    out = [f"- Inference: {len(metas) - len(stored)} of {len(metas)} sessions transcribed for this report"]
    if failed:
        out.append(f"- NOT in this report, their transcription failed: {', '.join(failed)}")
    if stored:
        dates = sorted({I.made_day(m) or "an unrecorded date" for m in stored.values()})
        checked = all(m["inference"]["checked"] for m in stored.values())
        out[0] += (
            f"; {len(stored)} from stored runs of {', '.join(dates)}, "
            + ("reused because audio, runtime, diarist-cli, models, settings, environment and device are the same now"
               if checked else
               "rescored as they are (`--metrics-only`): not compared with the runtime, models or audio of today")
        )
        differs: dict[str, list[str]] = {}
        for sid, m in stored.items():
            for d in m["inference"]["differs"]:
                differs.setdefault(I.explain([d]), []).append(names.get(sid, sid))
        out += [f"- NOT this config as it stands now (stored -> now): {what} ({', '.join(who)})" for what, who in differs.items()]
    groups = I.by_runtime(metas)
    how = I.mix(list(metas.values()))
    if how:
        out.append(f"- Engine: runtimes or devices {how}. The report's means and maxima may describe none of them alone:")
        out += [f"  - {label}: {', '.join(names.get(x, x) for x in sids)}" for label, sids in groups.items()]
    else:
        out.append(f"- Engine: {next(iter(groups))}")
    env = sorted({k for m in metas.values() for k in (m.get("identity") or {}).get("environment") or {}})
    if env:
        # Names only: a value can be a path of this PC.
        out.append(f"- Environment variables that reached the runtime: {', '.join(env)} (values in run.json)")
    return out


def mean_max(rows: list[dict], key: str) -> tuple[float | None, float | None]:
    vals = [r[key] for r in rows if isinstance(r.get(key), (int, float)) and not math.isnan(r[key])]
    if not vals:
        return None, None
    return sum(vals) / len(vals), max(vals)


ATTR_COLS = [
    ("DER c0.25", "der_c025"),
    ("DER c0", "der_c0"),
    ("JER", "jer"),
    ("WDER", "wder"),
    ("WDER near", "wder_near"),
    ("cpWER", "cpwer"),
    ("DI-cpWER", "dicpwer"),
    ("cp−DI", "attribution_loss"),
    ("tcpWER", "tcpwer"),
]


def table_rows(rows: list[dict]) -> list[str]:
    head = "| Session | Group | Min | Ref spk | Hyp spk | Count err | " + " | ".join(c for c, _ in ATTR_COLS) + " |"
    sep = "|" + "---|" * (6 + len(ATTR_COLS))
    out = [head, sep]
    for r in rows:
        out.append(
            f"| {r['label']} | {r['group']} | {r['audio_s'] / 60:.0f} | {r['ref_speakers']} | {r['hyp_speakers']} | "
            f"{signed(r['count_error'])} | " + " | ".join(pct(r.get(k)) for _, k in ATTR_COLS) + " |"
        )
    return out


def section(rows: list[dict]) -> list[str]:
    return [*table_rows(rows), ""] if rows else ["Not run in this report.", ""]


def quality_bar(results: list[dict]) -> list[str]:
    attr = [r for r in results if r["group"] in ("tuning", "heldout")]
    out = []
    if attr:
        mn, mx = mean_max(attr, "wder")
        ok = mn is not None and mn < 0.10 and mx < 0.20
        out.append(
            f"- WDER over the user meetings ({len(attr)}): mean {pct(mn)} %, max {pct(mx)} % "
            f"(bar: mean < 10, max < 20): {'met' if ok else 'NOT met'}"
        )
        far = [r["label"] for r in attr if abs(r["count_error"]) > 1]
        out.append(
            "- Speaker count within one on the user meetings: "
            + ("met" if not far else "NOT met (" + ", ".join(far) + ")")
        )
    for r in results:
        if r["group"] == "control":
            out.append(
                f"- Single-speaker control ({r['label']}): transcript has {r['hyp_speakers']} speaker(s), "
                f"diarizer pass {r.get('diar_hyp_speakers', '–')}: {'met' if r['hyp_speakers'] == 1 else 'NOT met'}"
            )
    if any(r["ref_source"] == "zoom-cue" for r in results):
        out.append(
            "- References are Zoom cue-level, not hand-labelled yet (docs/00 asks for hand-labelled meetings); "
            "treat the verdicts as provisional until data/eval/refs holds corrected references."
        )
    if not out:
        out.append("- No session of the gate groups in this report; the bar applies to the user meetings only.")
    return out


PUBLIC_TITLES = {
    "pub-meeting": "Open multi-party meetings, close-talk mix (AMI EN2002 Mix-Headset, ICSI)",
    "pub-far": "Distant single microphone, English (AMI EN2002 Array1-01, NOTSOFAR-1 single-channel devices)",
    "pub-phone": "Phone-quality calls, accented English (Earnings-22)",
    "pub-lang": "Other languages, close and distant (AliMeeting zh, SUMM-RE fr, Indic DiarBench hi)",
}


def public_sections(results: list[dict]) -> list[str]:
    """The public sets (docs/05 "Extend"), one table per group, with mean and
    max rows. Human references, so WER columns are word accuracy here."""
    pub = [r for r in results if r["group"] in PUBLIC_GROUPS]
    if not pub:
        return []
    lines = [
        "## Public sets (docs/05 Extend)",
        "",
        "Human-made references (word times from manual or forced alignment, or turn times), so cpWER, tcpWER and "
        "ORC-WER measure word accuracy here, unlike on the Zoom sessions. Mandarin rows are per character (CER). "
        "The scored region is each reference's annotated span plus 1 s.",
        "",
    ]
    for g in PUBLIC_GROUPS:
        rows = [r for r in pub if r["group"] == g]
        if not rows:
            continue
        lines += [f"### {PUBLIC_TITLES[g]}", "", *table_rows(rows)]
        lines += [*aggregate_rows(g, rows), ""]
    return lines


def aggregate_rows(name: str, rows: list[dict]) -> list[str]:
    if not rows:
        return []
    out = []
    for stat in ("mean", "max"):
        cells = []
        for _, k in ATTR_COLS:
            mn, mx = mean_max(rows, k)
            cells.append(pct(mn if stat == "mean" else mx))
        ce = [abs(r["count_error"]) for r in rows]
        cnt = f"{sum(ce) / len(ce):.1f}" if stat == "mean" else f"{max(ce)}"
        out.append(f"| {name} ({len(rows)}) | {stat} | | | | abs {cnt} | " + " | ".join(cells) + " |")
    return out


def _engine_arg(cfg: dict, flag: str) -> str | None:
    args = list(cfg.get("engine_args") or [])
    return args[args.index(flag) + 1] if flag in args[:-1] else None


def diar_preset_of(cfg: dict, meta: dict) -> str:
    """The fused pass's diarizer preset: engine_args, else what the CLI reported, else the runtime default."""
    arg = _engine_arg(cfg, "--asr.diar.preset")
    if arg:
        return f"{arg} (engine_args)"
    rep = meta.get("diar_preset")
    if rep and rep != "runtime default":
        return f"{rep} (diarist-cli's own choice)"
    return "v3-streaming (runtime default)"


def lookahead_of(cfg: dict, meta: dict) -> str:
    arg = _engine_arg(cfg, "--asr.streaming.rnnt_right_context")
    if arg:
        return f"{arg} (engine_args)"
    rep = meta.get("right_context")
    if rep and rep != "runtime default":
        return f"{rep} (diarist-cli's own choice)"
    if rep == "runtime default":
        return "runtime default (1)"
    return "not recorded (a diarist-cli build from before 0.1.0-beta.2 passes the runtime default, 1)"


def punctuation_line(meta: dict) -> str:
    if not meta.get("punctuation"):
        return "off (`transcript.punctuation = off` in the data root)"
    model = (((meta.get("identity") or {}).get("models") or {}).get("punctuation") or {}).get("name")
    return (
        f"on (`transcript.punctuation = auto`, model {model or 'not recorded'}); words, times and speakers are "
        "unchanged by construction, so cpWER, tcpWER and WDER equal the unpunctuated run's, while segments end at "
        "sentence ends, which moves DER, JER and ORC-WER"
    )


def loops_line(meta: dict) -> str:
    if not meta.get("collapse_loops"):
        return "not collapsed"
    if meta.get("loops") is None:
        return "collapse asked for, but the diarist-cli build has none"
    return "collapsed (`transcript.collapse_loops = on`, the app's default)"


def write_report(config: str, cfg: dict, results: list[dict], metas: dict[str, dict], path: Path,
                 failed: list[str] = ()) -> None:
    """The report of `results`. Its setup section describes the runs (`metas`,
    their run.json), never the folders the harness is pointed at now."""
    today = dt.date.today().isoformat()
    names = {r["session"]: r["label"] for r in results}
    order = {g: i for i, g in enumerate(GROUP_ORDER)}
    results = sorted(results, key=lambda r: (order.get(r["group"], 99), r["label"]))
    attr = [r for r in results if r["group"] in ("tuning", "heldout")]
    gate = [r for r in results if r["group"] not in PUBLIC_GROUPS]
    langs = sorted({r.get("language") or cfg["language"] for r in results})
    other_langs = [x for x in langs if lang_base(x) != "en"]
    fresh = {sid: m for sid, m in metas.items() if m["inference"]["fresh"]}
    total_wall = sum(m.get("wall_s") or 0 for m in fresh.values())
    total_audio = sum(m.get("audio_s") or 0 for m in fresh.values())
    lines = [
        f"# Eval: {config} ({today})",
        "",
        f"{cfg.get('description', '')}. Generated by `tools/eval/run.py --config {config}`; numbers are percentages unless a column says otherwise.",
        "",
        "## Setup",
        "",
        f"- Scored: {today}",
        *inference_lines(metas, names, failed),
        "- diarist-cli: " + per_run(metas, names, lambda m: f"sha256 `{str(m.get('cli_sha256') or 'not recorded')[:16]}`")
        + " (built from this repo; see tools/eval/.bin)",
        f"- ASR: {per_run(metas, names, lambda m: model_line(m, 'asr'))}",
        f"- Diarizer: {per_run(metas, names, lambda m: model_line(m, 'diarizer'))}; "
        f"preset {per_run(metas, names, lambda m: diar_preset_of(m, m))}",
        f"- Decoder lookahead (`rnnt_right_context`): {per_run(metas, names, lambda m: lookahead_of(m, m))}",
        f"- Punctuation: {per_run(metas, names, lambda m: punctuation_line(m))}",
        f"- Repeated-token loops: {per_run(metas, names, loops_line)}; "
        f"{sum((m.get('loops') or {}).get('words_removed') or 0 for m in metas.values())} words removed over these runs",
        "- diarist-cli flags: "
        + per_run(metas, names, lambda m: "`transcribe <16 kHz wav> --language <language> --rttm --format json --out ..."
                  + "".join(f" {a}" for a in engine_arg_flags(m)) + "`")
        + f", then `export --format rttm`; language {', '.join(langs)}",
        "- Engine command lines (from diarist-core's engine.log): "
        + "; ".join(f"`{c}`" for c in engine_commands(config, metas)),
        "- Word-to-speaker fusion: the runtime's own tags (start-anchored argmax); no app-side smoothing yet",
        f"- Text normaliser: {NORMALIZER_NAME}"
        + "".join(f"; {x}: {normalizer_name(x)}" for x in other_langs),
        f"- Speed, measured for this report on {len(fresh)} of {len(metas)} sessions: {total_wall / 60:.1f} min of GPU wall "
        f"time for {total_audio / 60:.0f} min of audio ({total_audio / max(total_wall, 1e-9):.1f}x real time; includes the "
        "standalone diarize pass where it ran)"
        if fresh else "- Speed: not measured, nothing was transcribed for this report",
        *(f"- VRAM not measured: {n}" for n in sorted({m.get("vram_not_measured") for m in fresh.values()} - {None})),
        "",
        "## Quality bar (docs/00)",
        "",
        *quality_bar(results),
        "",
        "## Transcript attribution (app output)",
        "",
        "DER/JER from the exported transcript RTTM (one span per transcript segment). WDER near = words within 1 s of a reference speaker change.",
        "",
        *(
            [
                "### User meetings (tuning and held-out)",
                "",
                *section(attr),
                "### Controls",
                "",
                *section([r for r in results if r["group"] in ("control", "overlap")]),
                "### Stress: in-room multi-speaker (reported separately)",
                "",
                "Shared room devices carry several people under one Zoom label, so the reference undercounts speakers. "
                "A diarizer that correctly splits those people is charged for it by DER, JER and WDER (the speaker map is one to one); "
                "read this row for the speaker count and for regressions between configs, not against the bar.",
                "",
                *section([r for r in results if r["group"] == "stress"]),
            ]
            if gate
            else []
        ),
        *public_sections(results),
        *(
            [
                "## Aggregates",
                "",
                "| Set | Stat | | | | Count err | " + " | ".join(c for c, _ in ATTR_COLS) + " |",
                "|" + "---|" * (6 + len(ATTR_COLS)),
                *aggregate_rows("Tuning", [r for r in results if r["group"] == "tuning"]),
                *aggregate_rows("Held-out", [r for r in results if r["group"] == "heldout"]),
                *aggregate_rows("Tuning + held-out", attr),
                "",
            ]
            if attr
            else []
        ),
        "## Standalone diarizer pass (`--rttm`)",
        "",
        "| Session | Hyp spk | Count err | DER c0.25 | miss | FA | conf | DER c0 | JER |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for r in results:
        if "diar_der_c025" in r:
            lines.append(
                f"| {r['label']} | {r['diar_hyp_speakers']} | {signed(r['diar_count_error'])} | {pct(r['diar_der_c025'])} | "
                f"{pct(r['diar_der_c025_miss'])} | {pct(r['diar_der_c025_fa'])} | {pct(r['diar_der_c025_conf'])} | "
                f"{pct(r['diar_der_c0'])} | {pct(r['diar_jer'])} |"
            )
    lines += [
        "",
        "## Words and speed",
        "",
        "Wall s covers the whole diarist-cli run (audio decode, transcribe, the standalone diarize pass of `--rttm`, import). "
        "Transcribe s is the `nemo-speech transcribe` step alone (engine.log creation to its words JSON). "
        "VRAM is the peak nvidia-smi delta during the transcribe step over the reading before the run (research/08 pitfall 10); – when not sampled. "
        "The speed columns are for sessions transcribed for this report only: a stored run has –, its times are in its run.json.",
        "",
        "| Session | Ref source | Ref words | Hyp words | Aligned | Near-change words | Ref changes | ORC-WER | Wall s | × real time | Transcribe s | VRAM Δ MiB |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for r in results:
        timed = r if r["session"] in fresh else {}
        rt = r["audio_s"] / timed["wall_s"] if timed.get("wall_s") else None
        lines.append(
            f"| {r['label']} | {r['ref_source']} | {r['ref_words']} | {r['hyp_words']} | {r['wder_pairs']} | "
            f"{r['wder_near_pairs']} | {r['ref_changes']} | {pct(r.get('orcwer'))} | {timed.get('wall_s') or '–'} | "
            f"{f'{rt:.1f}' if rt else '–'} | {timed.get('asr_wall_s') or '–'} | {timed.get('vram_asr_peak_delta_mib') or '–'} |"
        )
    lines += [
        "",
        "## Notes",
        "",
        f"- Zoom references ({sum(r['ref_source'] == 'zoom-cue' for r in results)} sessions): {CUE_TIMING_NOTE}. Overlapping speech is serialised and short backchannels are often missing, so DER is approximate there; speaker identity per cue is near ground truth, which is what WDER uses.",
        "- The Zoom transcript is machine output: cpWER, tcpWER and ORC-WER against it mix ASR disagreement with attribution. Word accuracy is judged on AMI only; cpWER − DI-cpWER is the attribution share.",
        "- AMI ES2002a: word-level manual annotation (ami_public_manual_1.6.2) for the SegLST reference, pyannote AMI-diarization-setup only_words RTTM for DER.",
        *(
            ["- Public sets: sources, licences, reference types and slices in docs/05 \"Extend\" and docs/research/20-public-eval-data.md; "
             "the Ref source column names each reference type."]
            if any(r["group"] in PUBLIC_GROUPS for r in results)
            else []
        ),
        "- DER collar 0.25 = ±0.25 s around reference boundaries (pyannote `collar=0.5`). Overlap is scored. The scored region is the whole recording, except AMI: its annotated span ±1 s, because the first 50 s of pre-meeting chatter is not transcribed (hypothesis words outside the span are dropped for the transcript metrics too).",
        "- AMI WER here is on the Mix-Headset (far-field mix) channel with this harness's normaliser, so it is not directly comparable with published AMI figures (usually IHM). Use it to compare configs.",
        "- Count err = hypothesis speakers − reference speakers (transcript speakers for the first table, diarizer labels for the second). Zoom labels count people with their own audio stream; the stress session's room devices hide several people behind one label, so its reference count is a lower bound.",
        f"- tcpWER collar {M.TCP_COLLAR_S:.0f} s. DI-cpWER treats each hypothesis word as its own segment. Nemotron word times run about 0.3 s late (research/08 pitfall 11); nothing here shifts them.",
        "- Quality bar (docs/00): WDER average < 10 % and max < 20 % over the user's meetings, exact speaker count on the single-speaker control, within one elsewhere.",
        "",
    ]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(lines), encoding="utf-8", newline="\n")
    log(f"wrote {path}")


def print_summary(results: list[dict]) -> None:
    print(f"{'session':<14}{'count':>6}{'DER25':>7}{'JER':>7}{'WDER':>7}{'near':>7}{'cpWER':>7}{'DIcp':>7}")
    for r in results:
        line = (
            f"{r['label']:<14}{signed(r['count_error']):>6}{pct(r['der_c025']):>7}{pct(r['jer']):>7}"
            f"{pct(r['wder']):>7}{pct(r['wder_near']):>7}{pct(r['cpwer']):>7}{pct(r['dicpwer']):>7}"
        )
        print(line.replace("–", "-"))  # the Windows console code page has no en dash


# --------------------------------------------------------------------------


def export_for_correction(s: Session, config: str) -> None:
    d = run_dir(config, s.id)
    if not (d / "transcript.json").is_file():
        raise SystemExit(f"no stored run for {s.id} under config {config}; run it first")
    doc = json.loads((d / "transcript.json").read_text(encoding="utf-8"))
    segs, _ = M.hyp_from_export(doc, s.id)
    out = REFS_OVERRIDE / s.id / "draft.seglst.jsonl"
    write_jsonl(out, segs)
    print(
        f"wrote {out}\nEdit speaker labels, boundaries and words, then save it as "
        f"{out.with_name('ref.seglst.jsonl')} (it then takes precedence over the Zoom reference)."
    )


# --------------------------------------------------------------------------
# WER-only mode: FLEURS slices from fleurs_fetch.py (no diarization reference)

FLEURS = WORK / "fleurs"
# The language tag the runtime honours per app code. The Nemotron 3.5 prompt
# dictionary (GGUF asr.rnnt.prompt_dictionary) has bare de, fr, it, hi, en, es
# (es-US) and pt (pt-PT), but no bare ja or zh: those run as auto. FLEURS es_419
# is Latin American and pt_br Brazilian, hence es-US and pt-BR.
FLEURS_TAGS = {"de": "de", "fr": "fr", "it": "it", "hi": "hi", "en": "en", "ja": "ja-JP", "es": "es-US", "pt": "pt-BR"}
# Model card FLEURS WER (CER for ja), Nemotron 3.5, by lookahead in ms:
# (language given, auto-detect). Right context R gives (R + 1) x 80 ms.
CARD = {
    "es": ({80: 4.87, 160: 4.64, 320: 4.39, 560: 4.26, 1120: 4.11}, {80: 5.04, 160: 4.82, 320: 4.48, 560: 4.34, 1120: 4.13}),
    "it": ({80: 5.23, 160: 4.85, 320: 4.83, 560: 4.41, 1120: 4.25}, {80: 5.28, 160: 4.89, 320: 4.84, 560: 4.47, 1120: 4.32}),
    "pt": ({80: 6.29, 160: 6.10, 320: 5.81, 560: 5.65, 1120: 5.48}, {80: 6.41, 160: 6.19, 320: 5.82, 560: 5.57, 1120: 5.47}),
    "hi": ({80: 8.13, 160: 7.97, 320: 7.41, 560: 7.05, 1120: 6.81}, {80: 11.47, 160: 10.83, 320: 9.88, 560: 9.26, 1120: 8.23}),
    "en": ({80: 9.43, 160: 8.88, 320: 8.27, 560: 7.99, 1120: 7.91}, {80: 9.72, 160: 9.34, 320: 8.84, 560: 8.80, 1120: 8.84}),
    "de": ({80: 9.81, 160: 9.21, 320: 8.83, 560: 8.42, 1120: 8.31}, {80: 9.90, 160: 9.37, 320: 8.87, 560: 8.58, 1120: 8.22}),
    "fr": ({80: 10.97, 160: 10.60, 320: 9.79, 560: 9.45, 1120: 9.03}, {80: 11.03, 160: 10.60, 320: 9.84, 560: 9.46, 1120: 9.02}),
    "ja": ({80: 13.87, 160: 12.90, 320: 12.22, 560: 11.91, 1120: 11.48}, {80: 14.97, 160: 13.85, 320: 13.00, 560: 12.38, 1120: 11.66}),
}
CER_LANGS = {"ja", "zh", "ko"}


def lookahead_ms(cfg: dict) -> int:
    args = list(cfg.get("engine_args") or [])
    r = 1
    if "--asr.streaming.rnnt_right_context" in args:
        r = int(args[args.index("--asr.streaming.rnnt_right_context") + 1])
    if r < 0:  # the GGUF's trained maximum
        r = 13 if cfg["asr"] == "nemotron-en" else 3
    return (r + 1) * 80


def fleurs_units(lang: str, text: str) -> list[str]:
    from common import normalize_text

    if lang == "en":
        return normalize_text(text)  # the harness normaliser, as for AMI and Zoom
    toks = multilingual_tokens(text)
    if lang in CER_LANGS:
        return [c for t in toks for c in t]
    return toks


def edit_counts(ref: list[str], hyp: list[str]) -> dict:
    from rapidfuzz.distance import Levenshtein

    sub = dele = ins = 0
    for op in Levenshtein.opcodes(ref, hyp):
        n_ref, n_hyp = op.src_end - op.src_start, op.dest_end - op.dest_start
        if op.tag == "replace":
            sub += min(n_ref, n_hyp)
            dele += max(0, n_ref - n_hyp)
            ins += max(0, n_hyp - n_ref)
        elif op.tag == "delete":
            dele += n_ref
        elif op.tag == "insert":
            ins += n_hyp
    n = len(ref)
    return {"ref_units": n, "hyp_units": len(hyp), "sub": sub, "del": dele, "ins": ins,
            "er": (sub + dele + ins) / n if n else float("nan")}


def fleurs_language(lang: str, mode: str) -> str:
    return {"given": FLEURS_TAGS[lang], "short": lang, "auto": "auto"}[mode]


def run_fleurs(config: str, cfg: dict, langs: list[str], mode: str, **how) -> tuple[list[dict], list[Session]]:
    """(rows, those whose transcription failed); `how` goes to runs_for."""
    jobs = []
    for lang in langs:
        root, rid = FLEURS / lang, f"fleurs-{lang}-{mode}"
        if not (root / "meta.json").is_file():
            raise SystemExit(f"{root} missing: run `uv run python -I fleurs_fetch.py --langs {lang}`")
        s = Session(id=rid, label=rid, kind="fleurs", group="fleurs", audio=root / "audio.wav", language=lang)
        jobs.append((s, fleurs_language(lang, mode)))
    metas, failed = runs_for(jobs, config, cfg, diarize=False, **how)
    out = []
    for s, tag in jobs:
        rid, lang, meta = s.id, s.language, metas.get(s.id)
        if meta is None:
            continue
        d, root = meta["dir"], FLEURS / lang
        fmeta = json.loads((root / "meta.json").read_text(encoding="utf-8"))
        refs = [json.loads(ln) for ln in (root / "refs.jsonl").read_text(encoding="utf-8").splitlines() if ln.strip()]
        doc = json.loads((d / "transcript.json").read_text(encoding="utf-8"))
        hyp_text = " ".join(s["text"] for s in sorted(doc.get("segments", []), key=lambda s: s["start_ms"]))
        ref_text = " ".join(r["raw_transcription"] for r in refs)
        res = edit_counts(fleurs_units(lang, ref_text), fleurs_units(lang, hyp_text))
        detected = None
        try:
            detected = json.loads((d / "engine.words.json").read_text(encoding="utf-8")).get("languages")
        except (OSError, ValueError):
            pass
        ms = lookahead_ms(meta)
        card = CARD.get(lang)
        res.update(
            config=config, lang=lang, mode=mode, tag=tag, metric="CER" if lang in CER_LANGS else "WER",
            utterances=len(refs), audio_s=fmeta["duration_s"], wall_s=meta.get("wall_s"),
            asr_wall_s=meta.get("asr_wall_s"), detected=detected, lookahead_ms=ms,
            card=(card[1 if mode == "auto" else 0].get(ms) if card and meta["asr"] == "nemotron-3.5" else None),
            asr=meta["asr"], inference_finished=meta.get("finished"),
        )
        (d / "metrics.json").write_text(json.dumps(res, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        if not meta["inference"]["fresh"]:
            log(f"[{rid}] scored from the stored run of {I.made_on(meta)}")
        log(f"[{rid}] {res['metric']} {100 * res['er']:.1f} % ({res['ref_units']} ref units), detected {detected}")
        out.append(res)
    return out, failed


def fleurs_report(path: Path, configs: dict) -> None:
    """One table over the current FLEURS runs (all configs and modes)."""
    rows, metas = [], {}
    for folder in sorted((WORK / "runs").glob("*/fleurs-*")):
        mj = I.current(folder) / "metrics.json"
        if not mj.is_file():
            continue
        r = json.loads(mj.read_text(encoding="utf-8"))
        if r.get("config") in configs:
            rows.append(r)
            meta = I.read_run(mj.parent) or {}
            r["made"] = I.made_on(meta)
            metas[f"{r['config']} {r['lang']} {r['mode']}"] = meta
    order = list(FLEURS_TAGS)
    rows.sort(key=lambda r: (order.index(r["lang"]) if r["lang"] in order else 99, r["config"], r["mode"]))
    today = dt.date.today().isoformat()
    lines = [
        f"# Eval: FLEURS slices, WER only ({today})",
        "",
        "Generated by `tools/eval/run.py --fleurs-report`. About 10 minutes of the FLEURS test split per language "
        "(`fleurs_fetch.py`: utterances in archive order, one recording per sentence, joined with 1.5 s of silence) "
        "through `diarist-cli transcribe --no-diarize --language <tag>`. WER in percent; CER for ja. "
        "Normaliser: the harness's for en (" + NORMALIZER_NAME + "); for the others NFKC, casefold, "
        "punctuation and symbols removed (combining marks kept). Card = the model card's FLEURS number at the same "
        "lookahead and mode (full test split, NVIDIA's normaliser), for Nemotron 3.5 only.",
        "",
        *I.stored_runs_note(metas),
        "",
        "| Lang | Config | ASR | Lookahead | Mode | Tag passed | Detected | Utt | Ref units | WER/CER | Sub | Del | Ins | Card | Run made | Transcribe s then |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for r in rows:
        cfg = configs.get(r["config"], {})
        lines.append(
            f"| {r['lang']} | {r['config']} | {r.get('asr') or cfg.get('asr', '?')} | {r['lookahead_ms']} ms | {r['mode']} | `{r['tag']}` | "
            f"{', '.join(r.get('detected') or []) or '–'} | {r['utterances']} | {r['ref_units']} | {pct(r['er'])} ({r['metric']}) | "
            f"{r['sub']} | {r['del']} | {r['ins']} | {r['card'] if r.get('card') is not None else '–'} | {r['made']} | {r.get('asr_wall_s') or '–'} |"
        )
    lines += [
        "",
        "Notes: a 10-minute slice is 37 to 55 utterances, so one or two points either way is noise. FLEURS references "
        "write numbers as digits and the runtime has no ITN grammars configured, so spoken numbers count as errors on "
        "both sides of the comparison. The EN model ignores `--language` (diarist passes it only to multilingual models).",
        "",
    ]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(lines), encoding="utf-8", newline="\n")
    log(f"wrote {path}")


def command_line(ap: argparse.ArgumentParser, a: argparse.Namespace, **change) -> str:
    """This command with some arguments changed, quoted for bash and PowerShell,
    and under it the DIARIST_EVAL_* variables it needs: they choose the engine."""
    out = ["uv", "run", "python", "-I", "run.py"]
    for x in ap._actions:
        v = {**vars(a), **change}.get(x.dest)
        if v is not None and v != x.default:
            out += x.option_strings[:1] if v is True else [x.option_strings[0], str(v)]
    env = [f"{k}={v}" for k, v in sorted(os.environ.items()) if k.startswith("DIARIST_EVAL_")]
    return shlex.join(out) + (f"\n  with these variables set, as now: {'; '.join(env)}" if env else "")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--config", help="required except with --fleurs-report")
    ap.add_argument("--sessions", default="all", help="comma-separated session ids, or all")
    ap.add_argument(
        "--groups",
        help="comma-separated groups: keep only sessions in them (with --sessions all, every session of those groups)",
    )
    ap.add_argument(
        "--sessions-file", type=Path, default=EVAL_DIR / "sessions.toml",
        help="sessions.toml (private, default) or sessions.public.toml (the public sets, docs/05 Extend)",
    )
    ap.add_argument("--configs-file", type=Path, default=EVAL_DIR / "configs.toml")
    ap.add_argument("--force", action="store_true", help="transcribe again whatever is stored (the stored runs are kept)")
    ap.add_argument("--transcribe-only", action="store_true")
    ap.add_argument(
        "--no-diar-pass", action="store_true",
        help="leave out the standalone diarize pass of --rttm (about half the GPU time; the transcript, its tags "
        "and the transcribe step are unchanged; the report then has no standalone-diarizer rows)",
    )
    ap.add_argument("--metrics-only", action="store_true",
                    help="never run the GPU: rescore the stored runs whatever they were made with, and say so in the report")
    ap.add_argument("--before", metavar="DATE", type=lambda x: dt.datetime.fromisoformat(x).isoformat(),
                    help="with --metrics-only: score the newest runs finished before this date (2026-12-24 or 2026-12-24T15:00)")
    ap.add_argument("--export-for-correction", metavar="SESSION")
    ap.add_argument("--out", type=Path, help="report path (default docs/eval/<date>-<config>.md)")
    ap.add_argument("--no-report", action="store_true")
    ap.add_argument(
        "--fleurs", metavar="LANGS",
        help="WER-only mode on the FLEURS slices of fleurs_fetch.py: comma-separated app codes, or all",
    )
    ap.add_argument(
        "--fleurs-language", choices=("given", "auto", "short"), default="given",
        help="given: the tag the runtime honours (ja-JP, es-US, pt-BR, bare de fr it hi en); "
        "short: the app's bare code; auto: detection",
    )
    ap.add_argument("--fleurs-report", action="store_true", help="write docs/eval/<date>-fleurs.md from stored FLEURS runs")
    a = ap.parse_args()

    configs = tomllib.loads(a.configs_file.read_text(encoding="utf-8"))
    if a.fleurs_report:
        fleurs_report(a.out or DOCS_EVAL / f"{dt.date.today().isoformat()}-fleurs.md", configs)
        return
    if not a.config:
        raise SystemExit("--config is required")
    if a.config not in configs:
        raise SystemExit(f"unknown config {a.config!r}; known: {', '.join(configs)}")
    cfg = configs[a.config]
    if cfg.get("skip"):
        raise SystemExit(f"config {a.config} is not runnable: {cfg['skip']}")
    if cfg.get("replay") and not (a.metrics_only or a.export_for_correction):
        # Its words come from cached runs through the file import, never from
        # a transcription: `gapfill.py run --config <c>`, then --metrics-only.
        raise SystemExit(
            f"config {a.config} is scored from replayed cached words (gapfill.py run); use --metrics-only"
        )
    if a.before and (cfg.get("replay") or not a.metrics_only):
        raise SystemExit("--before goes with --metrics-only, on a config that is transcribed")
    if a.fleurs:
        langs = list(FLEURS_TAGS) if a.fleurs == "all" else [x.strip() for x in a.fleurs.split(",") if x.strip()]
        for lang in langs:
            if lang not in FLEURS_TAGS:
                raise SystemExit(f"unknown language {lang!r}; known: {', '.join(FLEURS_TAGS)}")
        def command(left):
            return command_line(ap, a, force=True, fleurs=",".join(s.language for s in left))

        res, failed = run_fleurs(a.config, cfg, langs, a.fleurs_language, force=a.force, metrics_only=a.metrics_only,
                                 command=command, before=a.before)
        for r in res:
            print(f"{r['lang']:<4}{r['mode']:<7}{r['tag']:<8}{r['metric']} {100 * r['er']:5.1f}  card {r['card']}")
        if failed:
            raise SystemExit(still_to_do(failed, a.force, command))
        return
    sessions = load_sessions(a.sessions_file)
    if a.export_for_correction:
        export_for_correction(sessions[a.export_for_correction], a.config)
        return
    ids = list(sessions) if a.sessions == "all" else [x.strip() for x in a.sessions.split(",") if x.strip()]
    for sid in ids:
        if sid not in sessions:
            raise SystemExit(f"unknown session {sid!r}; known: {', '.join(sessions)}")
    if a.groups:
        groups = {g.strip() for g in a.groups.split(",") if g.strip()}
        ids = [sid for sid in ids if sessions[sid].group in groups]
        if not ids:
            raise SystemExit(f"no session in groups {', '.join(sorted(groups))}")

    def command(left):
        # --transcribe-only: a report on the rest would replace the whole one.
        return command_line(ap, a, force=True, transcribe_only=True, sessions=",".join(s.id for s in left), groups=None)

    metas, failed = runs_for(
        [(sessions[sid], session_language(sessions[sid], cfg)) for sid in ids], a.config, cfg, force=a.force,
        metrics_only=a.metrics_only, command=command, before=a.before, diar_pass=not a.no_diar_pass,
    )
    trouble = still_to_do(failed, a.force, command) if failed else None
    if a.transcribe_only:
        if trouble:
            raise SystemExit(trouble)
        return
    results = []
    for sid, meta in metas.items():
        log(f"[{sid}] scoring")
        results.append(score(sessions[sid], meta))
    if not results:
        raise SystemExit(trouble or "nothing to score")
    print_summary(results)
    stored = sum(not m["inference"]["fresh"] for m in metas.values())
    if stored:
        log(f"{stored} of {len(results)} results score stored runs, not inference made now")
    if not a.no_report:
        # sessions.public.toml -> <date>-<config>-public.md, so a run of the
        # public sets never overwrites the gate report of the same day.
        stem = a.sessions_file.stem.removeprefix("sessions").lstrip(".")
        suffix = f"-{stem}" if stem else ""
        out = a.out or DOCS_EVAL / f"{dt.date.today().isoformat()}-{a.config}{suffix}.md"
        write_report(a.config, cfg, results, metas, out, [s.label for s in failed])
    if trouble:
        raise SystemExit(trouble)


if __name__ == "__main__":
    main()
