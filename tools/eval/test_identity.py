"""Synthetic checks for the eval cache (identity.py, run.py, gapfill.py): a stored
run stands in for a transcription only when everything that decides its words is
the same, no finished run is ever lost, and stored inference is never reported
as a speed measurement.

Every runtime, model, WAV and diarist-cli here is a tiny fake file in a
temporary folder. No GPU, no network, no private data; the real .work is never
touched.

  uv run python -I -m pytest test_identity.py   (or: uv run python -I test_identity.py)
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import types
import wave
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gapfill as G  # noqa: E402
import identity as I  # noqa: E402
import levers as L  # noqa: E402
import nemo_direct as N  # noqa: E402
import phase as P  # noqa: E402
import run as R  # noqa: E402

CUDA, VULKAN = "nemo-speech-0.2.0-windows-x86_64-cuda", "nemo-speech-0.2.0-windows-x86_64-vulkan"
NVIDIA, AMD = "NVIDIA GeForce RTX 3080", "AMD Radeon RX 6800"
DEVICES = {"cuda": "cuda:0", "vulkan": "vulkan:0", "cpu": "cpu"}
OLD_S = 1_700_000_000  # an mtime well in the past


def put(path: Path, data: bytes | str, mtime: int = OLD_S) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data.encode() if isinstance(data, str) else data)
    os.utime(path, (mtime, mtime))
    return path


class FakeSampler:
    base = 1000

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return None

    def peak_delta(self, *a):
        return 1400


class Rig:
    """run.py on a temporary folder. `cli` stands in for diarist-cli as the
    real one behaves where it matters: a data root keeps the engine its last
    `models scan` found, whatever --engine-dir says later (seen with the real
    diarist-cli 0.1.0-beta.4: `engine list` under another --engine-dir still
    shows the old selection); `transcribe` runs that engine, writes engine.log
    and reports the package's device."""

    def __init__(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.transcribed: list[str] = []  # engine folder names, in order
        self.cli_calls: list[tuple] = []
        self.report_device: str | None = None  # a device the CLI reports instead
        self.fail: set[str] = set()  # sessions whose transcription fails
        self.scan_works = True
        self.while_running = lambda: None
        self.adapter = NVIDIA
        self.log = ""
        self._saved: list[tuple] = []

    def patch(self, obj, name, value):
        self._saved.append((obj, name, getattr(obj, name)))
        setattr(obj, name, value)

    @staticmethod
    def new_process() -> None:
        for memo in (I._digest, I.doctor, I.driver_of, I.say_once):
            memo.cache_clear()

    def __enter__(self) -> "Rig":
        self.new_process()
        r = self.root
        for name, marker in ((CUDA, "ggml-cuda.dll"), (VULKAN, "ggml-vulkan.dll")):
            put(r / "engine" / name / "bin" / "nemo-speech.exe", f"exe of {name}")
            put(r / "engine" / name / "bin" / marker, f"backend of {name}")
        self.models = r / "models"
        for m in json.loads((R.REPO / "manifests" / "models.json").read_text(encoding="utf-8")):
            base = self.models / Path(*m["dir"].split("/")) if m.get("dir") else (
                self.models / Path(*m["repo"].split("/")) / m["revision"])
            put(base / Path(*m["file"].split("/")), f"weights of {m['name']}")
            for f in m.get("files") or []:
                put(base / Path(*f["path"].split("/")), f"{f['path']} of {m['name']}")
        put(r / "bin" / "diarist-cli.exe", "cli build 1")
        self.wav = r / "audio" / "s1.wav"
        self.write_wav(b"\x01\x00" * 16000)
        put(r / "ref" / "s1.jsonl", json.dumps(
            {"session_id": "s1", "speaker": "A", "start_time": 0.0, "end_time": 1.0, "words": "hello"}) + "\n")
        put(r / "ref" / "s1.rttm", "SPEAKER s1 1 0.000 1.000 <NA> <NA> A <NA> <NA>\n")
        q = lambda p: json.dumps(str(p))  # noqa: E731
        put(r / "sessions.toml", "".join(
            f'[sessions.{sid}]\nlabel = "{sid.upper()}"\nkind = "ref"\ngroup = "tuning"\naudio = {q(self.wav)}\n'
            f'ref_seglst = {q(r / "ref" / "s1.jsonl")}\nref_rttm = {q(r / "ref" / "s1.rttm")}\n' for sid in ("s1", "s2")))
        put(r / "configs.toml", '[c]\ndescription = "Test"\nasr = "nemotron-en"\ndiarizer = "nemotron-3-diarization"\nlanguage = "en"\n')
        self.patch(R, "WORK", r / "work")
        self.patch(R, "CLI", r / "bin" / "diarist-cli.exe")
        self.patch(R, "MODELS_DIR", self.models)
        self.patch(R, "ENGINE_DIR", r / "engine" / CUDA)
        self.patch(R, "cli", self.cli)
        self.patch(R, "probe", self.probe)
        self.patch(R.gpu, "wait_idle", lambda *a, **k: None)
        self.patch(R.gpu, "Sampler", FakeSampler)
        self.patch(G, "WORK", r / "work")
        self.patch(I, "run_doctor", self.doctor)
        self.patch(R.gpu, "nvidia_adapters", lambda: [{"name": NVIDIA, "driver": "610.88"}])
        self.patch(R.gpu, "windows_adapters", lambda: [
            {"name": AMD, "driver": "32.0.1.2", "vendor": "Advanced Micro Devices, Inc."},
            {"name": NVIDIA, "driver": "32.0.16.1088", "vendor": "NVIDIA"}])
        self.patch(R.M, "meeting_metrics", self.metrics)
        self.patch(R.M, "diarization_metrics", lambda *a, **k: dict(
            hyp_speakers=1, count_error=0, der_c025=0.1, der_c025_miss=0.0, der_c025_fa=0.0, der_c025_conf=0.0, der_c0=0.1, jer=0.1))
        return self

    def __exit__(self, *exc):
        for obj, name, value in reversed(self._saved):
            setattr(obj, name, value)
        self._tmp.cleanup()

    def doctor(self, engine_dir: Path) -> dict:
        """The 0.2.0 packages' reports, shortened as in crates/core/src/models/doctor.rs."""
        backend = engine_dir.name.rsplit("-", 1)[-1]
        name = {"cuda": "CUDA0", "vulkan": "Vulkan0"}.get(backend)
        gpus = [{"index": 0, "name": name, "description": self.adapter, "type": "gpu"}] if name else []
        return {"version": "0.2.0", "features": {"asr": True, "backend_cuda": backend == "cuda", "backend_vulkan": backend == "vulkan"},
                "devices": [*gpus, {"index": 1, "name": "CPU", "description": "AMD Ryzen 9 5900X   ", "type": "cpu"}]}

    def write_wav(self, pcm: bytes, mtime: int = OLD_S) -> None:
        self.wav.parent.mkdir(parents=True, exist_ok=True)
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(pcm)
        os.utime(self.wav, (mtime, mtime))

    @staticmethod
    def probe(path):
        with wave.open(str(path), "rb") as w:
            return {"codec": "pcm_s16le", "rate": 16000, "channels": 1, "duration": w.getnframes() / 16000}

    @staticmethod
    def metrics(*a, **k):
        keys = ("der_c025", "der_c0", "jer", "wder", "wder_near", "cpwer", "dicpwer", "attribution_loss", "tcpwer", "orcwer")
        return dict({x: 0.1 for x in keys}, ref_speakers=1, hyp_speakers=1, count_error=0, ref_words=1, hyp_words=1,
                    wder_pairs=1, wder_near_pairs=0, ref_changes=0, wer=0.1, w_del=1, w_ins=0, w_sub=0, gaps=0, gaps_5s=0,
                    cp_errors=1, cp_length=10)

    def cli(self, data: Path, *args, capture=True):
        import sqlite3

        self.cli_calls.append(args)
        state = data / "engine.txt"
        out = err = ""
        if args[:2] == ("models", "select"):
            (data / f"{args[2]}.txt").write_text(args[3], encoding="utf-8")
        elif args[:2] == ("models", "scan"):
            data.mkdir(parents=True, exist_ok=True)
            if self.scan_works or not state.is_file():
                state.write_text(str(R.ENGINE_DIR), encoding="utf-8")
            con = sqlite3.connect(data / "diarist.db")
            con.executescript(
                "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);"
                "CREATE TABLE IF NOT EXISTS meetings (id INTEGER, current_run_id INTEGER);"
                "CREATE TABLE IF NOT EXISTS transcript_runs (id INTEGER, engine_info TEXT);")
            con.close()
        elif args[0] == "transcribe":
            engine = Path(state.read_text(encoding="utf-8"))
            self.transcribed.append(engine.name)
            if args[args.index("--title") + 1] in self.fail:
                Path(args[args.index("--out") + 1]).write_text("half a transcript", encoding="utf-8")
                raise RuntimeError("diarist-cli transcribe failed (1)")
            n = len(self.transcribed)
            meeting = data / "audio" / f"m{n}"
            device = DEVICES[engine.name.rsplit("-", 1)[-1]]
            dbg = lambda a: '"' + str(a).replace("\\", "\\\\") + '"'  # noqa: E731
            exe = engine / "bin" / "nemo-speech.exe"
            asr, diar = (self.model((data / f"{role}.txt").read_text(encoding="utf-8")) for role in ("asr", "diarizer"))
            lines = [["transcribe", meeting / "source.wav", "--model", asr, "--stream", "--diarize", "--diar-model", diar,
                      "--device", device, "--json", "--output", meeting / "source.words.json"]]
            if "--rttm" in args:
                lines.append(["diarize", meeting / "source.wav", "--model", diar, "--device", device, "--format", "rttm"])
                put(meeting / "diarization.rttm", "SPEAKER s1 1 0.000 1.000 <NA> <NA> 0 <NA> <NA>\n", int(time.time()) + 9)
            put(meeting / "engine.log", "".join(f"\n$ {dbg(exe)} {' '.join(dbg(a) for a in ln)}\n" for ln in lines))
            put(meeting / "source.words.json", '{"words": []}', int(time.time()) + 5)
            self.while_running()
            Path(args[args.index("--out") + 1]).write_text(
                json.dumps({"segments": [], "speakers": [], "made_by": engine.name, "n": n}), encoding="utf-8")
            out = f"meeting {n} (m{n})\n"
            err = (f"engine 0.2.0 | device {self.report_device or device} | asr {asr.stem} | diarizer {diar.stem} | "
                   "lookahead 13 | diar preset v3-offline\n")
        elif args[0] == "export":
            Path(args[args.index("--out") + 1]).write_text(
                "SPEAKER s1 1 0.000 1.000 <NA> <NA> S1 <NA> <NA>\n", encoding="utf-8")
        return subprocess.CompletedProcess(args, 0, out, err)

    def model(self, name: str) -> Path:
        m = next(x for x in json.loads((R.REPO / "manifests" / "models.json").read_text(encoding="utf-8")) if x["name"] == name)
        return self.models / Path(*m["repo"].split("/")) / m["revision"] / m["file"]

    def run(self, *args, sessions="s1", report=False) -> str:
        """run.py's main() on config c; the report's text with report=True."""
        out = self.root / "report.md"
        argv = ["run.py", "--config", "c", "--sessions", sessions, "--sessions-file", str(self.root / "sessions.toml"),
                "--configs-file", str(self.root / "configs.toml"), *(["--out", str(out)] if report else ["--no-report"]), *args]
        old, err = sys.argv, io.StringIO()
        sys.argv = argv
        self.new_process()
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                R.main()
        finally:
            sys.argv = old
            self.log = err.getvalue()
        return out.read_text(encoding="utf-8") if report else ""

    def config(self, extra: str = "", asr="nemotron-en", language="en") -> None:
        put(self.root / "configs.toml", f'[c]\ndescription = "Test"\nasr = "{asr}"\ndiarizer = "nemotron-3-diarization"\n'
                                        f'language = "{language}"\n{extra}\n')

    def folder(self, sid="s1") -> Path:
        return R.run_dir("c", sid)

    def runs(self, sid="s1") -> list[dict]:
        return I.stored_runs(R.session_dir("c", sid))

    def make_legacy(self, sid="s1", **fields) -> None:
        """The current run as run.py wrote it before identities: its files
        directly in the session folder."""
        d = self.folder(sid)
        meta = {k: v for k, v in self.stored(sid).items() if not k.startswith("identity") and k != "vram_not_measured"}
        meta.update({"finished": "2026-10-27T04:06:38", "wall_s": 28.6, "asr_wall_s": 28.0, "audio_s": 60.0}, **fields)
        for p in d.iterdir():
            p.replace(d.parent / p.name)
        d.rmdir()
        (d.parent / "run.json").write_text(json.dumps(meta), encoding="utf-8")

    def stored(self, sid="s1") -> dict:
        return json.loads((R.run_dir("c", sid) / "run.json").read_text(encoding="utf-8"))


# --------------------------------------------------------------------------
# The reported bug


def test_a_cuda_run_is_not_reused_for_the_vulkan_package():
    with Rig() as rig:
        rig.run()
        rig.run()
        assert rig.transcribed == [CUDA], "the same setup reuses the stored run"
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.run()
        assert len(rig.transcribed) == 2, "the CUDA run was returned for the Vulkan package"


def test_a_changed_engine_dir_runs_that_engine_in_an_existing_data_root():
    # diarist-cli runs the engine its data root has stored: --engine-dir only
    # tells `models scan` where to look.
    with Rig() as rig:
        rig.run()
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.run("--force")
        assert rig.transcribed == [CUDA, VULKAN]


def raises(kind, fn, *parts: str) -> None:
    try:
        fn()
    except kind as e:
        assert all(p in str(e) for p in parts), str(e)
        return
    raise AssertionError(f"no {kind.__name__}")


# --------------------------------------------------------------------------
# One field at a time


def change_file(path_of):
    """Another content of the same size, as a rebuilt DLL or a respun model."""
    def change(rig):
        p = path_of(rig)
        put(p, bytes(reversed(p.read_bytes())), OLD_S + 60)
    return change


def set_setting(key, value):
    return lambda rig: R.set_setting(rig.root / "work" / "data" / "c", key, value)


def set_env(key, value):
    def change(rig):
        rig.patch(I.os, "environ", {**os.environ, key: value})
    return change


PUNCT = 'punctuation = true'
FIELDS = {
    "audio.sha256": lambda rig: rig.write_wav(b"\x02\x00" * 16000, OLD_S),
    "audio.shift_ms": lambda rig: rig.config("audio_shift_ms = 20"),
    "audio.peak_dbfs": lambda rig: rig.config("audio_peak_dbfs = -3.0"),
    "runtime.sha256": change_file(lambda rig: rig.root / "engine" / CUDA / "bin" / "ggml-cuda.dll"),
    "cli.sha256": change_file(lambda rig: R.CLI),
    "models.asr.sha256": change_file(lambda rig: rig.model("nemotron-en")),
    "models.asr.name": lambda rig: rig.config(asr="nemotron-3.5"),
    "models.diarizer.sha256": change_file(lambda rig: rig.model("nemotron-3-diarization")),
    "models.asr.sidecar_sha256": lambda rig: put(
        rig.model("nemotron-en").with_name(rig.model("nemotron-en").name + ".meet.json"), '{"file_right_context": 1}'),
    "models.punctuation": lambda rig: rig.config(PUNCT),
    "settings.language": lambda rig: rig.config(language="en-GB"),
    "settings.engine_args": lambda rig: rig.config('engine_args = ["--verbatim"]'),
    "settings.punctuation": lambda rig: rig.config(PUNCT),
    "settings.collapse_loops": lambda rig: rig.config("collapse_loops = false"),
    "data_root.engine.file_lookahead": set_setting("engine.file_lookahead", "low"),
    "data_root.models.user.json": lambda rig: put(rig.root / "work" / "data" / "c" / "models.user.json", "[]"),
    "environment.GGML_SKINNY_Q8": set_env("GGML_SKINNY_Q8", "0"),
    "environment.NEMO_SPEECH_ASR_STREAMING_RNNT_RIGHT_CONTEXT": set_env("NEMO_SPEECH_ASR_STREAMING_RNNT_RIGHT_CONTEXT", "3"),
    "device.adapter": lambda rig: setattr(rig, "adapter", AMD),
    "device.driver": lambda rig: rig.patch(R.gpu, "nvidia_adapters", lambda: [{"name": NVIDIA, "driver": "611.02"}]),
}


def test_every_identity_field_alone_stops_the_reuse_and_is_named():
    for field, change in FIELDS.items():
        with Rig() as rig:
            rig.run()
            rig.run()
            assert len(rig.transcribed) == 1, f"{field}: not reused before the change"
            change(rig)
            rig.run()
            assert len(rig.transcribed) == 2, f"{field}: a run made with another value was reused"
            assert f"{field}: " in rig.log or f"{field}." in rig.log, f"{field} is not named in:\n{rig.log}"
            rig.run()
            assert len(rig.transcribed) == 2, f"{field}: the new run is not reused"


def test_a_file_or_folder_an_argument_or_variable_names_counts():
    # The path in engine_args stayed the same and the edited file was not noticed.
    for name in ("value", "flag=value", "folder", "variable"):
        with Rig() as rig:
            f = put(rig.root / "boost" / "words.txt", "words A")
            if name == "variable":
                set_env("NEMO_SPEECH_ASR_BOOST_FILE", str(f))(rig)
            else:
                rig.config("engine_args = [%s]" % {
                    "value": f"'--boost', '{f}'", "flag=value": f"'--boost={f}'", "folder": f"'--boost', '{f.parent}'"}[name])
            rig.run()
            rig.run()
            assert len(rig.transcribed) == 1, name
            put(f, "words B", OLD_S + 60)
            rig.run()
            assert len(rig.transcribed) == 2, f"{name}: the run made with the old file was reused"
            assert ("environment.NEMO_SPEECH_ASR_BOOST_FILE" if name == "variable" else "settings.engine_args") in rig.log


def test_another_ffmpeg_version_in_the_wav_header_changes_nothing():
    # ffmpeg writes its version into a LIST chunk before the samples.
    def tagged(path, version: bytes):
        data = path.read_bytes()
        info = b"INFOISFT" + len(version).to_bytes(4, "little") + version
        put(path, data[:36] + b"LIST" + len(info).to_bytes(4, "little") + info + data[36:])

    with Rig() as rig:
        tagged(rig.wav, b"Lavf61.7.100\0\0")
        rig.run()
        rig.write_wav(b"\x01\x00" * 16000)
        tagged(rig.wav, b"Lavf62.13.100\0")
        rig.run()
        assert len(rig.transcribed) == 1
        # PCM that is not a WAV is compared as a file.
        assert I.audio_sha256(put(rig.root / "a.w64", "riff\x2e\x91")) == I.sha256_file(rig.root / "a.w64")


def test_every_file_of_the_punctuation_model_counts():
    def folder(rig):
        return rig.models / "horizon-labs" / "punctuation-restoration-small"

    for name in ("onnx/model_quantized.onnx", "tokenizer.json", "diarist-onnxruntime.dll"):
        with Rig() as rig:
            rig.config(PUNCT)
            rig.run()
            rig.run()
            assert len(rig.transcribed) == 1
            change_file(lambda r: folder(r) / name)(rig)
            rig.run()
            assert len(rig.transcribed) == 2 and "models.punctuation." in rig.log, name


def test_where_the_files_are_does_not_matter():
    with Rig() as rig:
        rig.run()
        engine = shutil.copytree(rig.root / "engine" / CUDA, rig.root / "elsewhere" / CUDA)
        models = shutil.copytree(rig.models, rig.root / "elsewhere" / "models")
        R.ENGINE_DIR, R.MODELS_DIR, rig.models = Path(engine), Path(models), Path(models)
        R.CLI = Path(shutil.copy(R.CLI, rig.root / "elsewhere" / "diarist-cli.exe"))
        os.utime(R.CLI)
        rig.run()
        assert len(rig.transcribed) == 1


def test_the_same_folder_name_with_another_build_is_another_runtime():
    with Rig() as rig:
        rig.run()
        other = Path(shutil.copytree(rig.root / "engine" / CUDA, rig.root / "elsewhere" / CUDA))
        put(other / "bin" / "nemo_speech_asr.dll", "one more file")
        R.ENGINE_DIR = other
        rig.run()
        assert len(rig.transcribed) == 2 and "runtime.sha256" in rig.log


def test_unknown_is_never_equal():
    a = {"version": 1, "device": {"adapter": None}, "unknown": {"device.adapter": "doctor failed"}}
    assert [k for k, *_ in I.diff(a, a)] == ["device.adapter"]
    assert I.diff({"a": {"b": 1}, "unknown": {}}, {"a": {"b": 1}, "unknown": {}}) == []
    assert I.diff({"a": {}}, {"a": {"b": 1}}) == [("a.b", None, 1)]


def test_a_tool_that_fails_once_stops_a_plain_run_before_the_gpu():
    # It used to make every session again: 610.88 -> 32.0.16.1088 for one card.
    def no_doctor(engine_dir):
        raise RuntimeError("exit code 1: timeout")

    for break_it, field in ((lambda rig: rig.patch(R.gpu, "nvidia_adapters", lambda: []), "device.driver is unknown"),
                            (lambda rig: rig.patch(I, "run_doctor", no_doctor), "device.adapter is unknown")):
        with Rig() as rig:
            smi = R.gpu.nvidia_adapters
            rig.run(sessions="s1,s2")
            break_it(rig)
            raises(SystemExit, lambda: rig.run(sessions="s1,s2"), field, "Nothing was transcribed", "--force", "--metrics-only")
            assert len(rig.transcribed) == 2
            rig.run("--metrics-only", sessions="s1,s2")
            assert len(rig.transcribed) == 2
            rig.run("--force")
            assert len(rig.transcribed) == 3 and "these runs will not be reused later: device." in rig.log
            assert "device.driver" in rig.stored()["identity"]["unknown"]
            # Works again: the runs that recorded everything are still there.
            rig.patch(R.gpu, "nvidia_adapters", smi)
            rig.patch(I, "run_doctor", rig.doctor)
            rig.run(sessions="s1,s2")
            assert len(rig.transcribed) == 3


def test_a_missing_model_or_runtime_stops_before_the_gpu():
    with Rig() as rig:
        R.ENGINE_DIR = rig.root / "engine"  # the folder above the packages
        raises(SystemExit, rig.run, "must name one runtime package")
        R.ENGINE_DIR = rig.root / "engine" / CUDA
        R.CLI = rig.root / "nowhere.exe"
        raises(SystemExit, rig.run, "--metrics-only")
        assert rig.transcribed == []


def test_engine_args_cannot_move_the_device():
    for arg in ('"--device", "cpu"', '"--device=cpu"', '"--backend", "cpu"'):
        with Rig() as rig:
            rig.config(f"engine_args = [{arg}]")
            raises(SystemExit, rig.run, "the device follows the package")
            assert rig.transcribed == []


def test_a_session_moved_to_another_recording_is_converted_again():
    # The converted WAV used to be kept while it was newer than its source, so
    # an older recording under the same session id kept the first one's words.
    with Rig() as rig:
        source = {"pcm": b"\x01\x00" * 16000}
        real = R.probe
        R.probe = lambda p: {**real(rig.wav), "codec": "aac"} if Path(p).suffix == ".m4a" else real(p)

        def ffmpeg(cmd, **k):
            with wave.open(cmd[-1], "wb") as w:
                w.setparams((1, 2, 16000, 0, "NONE", ""))
                w.writeframes(source["pcm"])

        rig.patch(R, "subprocess", types.SimpleNamespace(run=ffmpeg))
        put(rig.root / "a.m4a", "recording a", OLD_S)
        put(rig.root / "b.m4a", "recording b", OLD_S - 1000)  # older than a, and than the WAV made of it
        s = R.Session(id="s1", label="S1", kind="ref", group="tuning", audio=rig.root / "a.m4a")
        with contextlib.redirect_stderr(io.StringIO()):
            wav, _ = R.wav_for(s)
            before = wav.read_bytes()
            s.audio, source["pcm"] = rig.root / "b.m4a", b"\x07\x00" * 16000
            wav, _ = R.wav_for(s)
        assert wav.read_bytes() != before


def test_a_prepared_wav_is_written_once_and_named_after_its_source():
    with Rig() as rig:
        rig.config("audio_shift_ms = 20")
        rig.run()
        first, = (rig.root / "work" / "wav").iterdir()
        made = first.stat().st_mtime_ns
        with open(first, "rb"):  # another run is reading it
            rig.run()
        assert len(rig.transcribed) == 1 and first.stat().st_mtime_ns == made
        # Another source or another setting is another file, and the first one stays.
        rig.write_wav(b"\x02\x00" * 16000)
        rig.run()
        rig.config("audio_shift_ms = 40")
        rig.run()
        assert len(rig.transcribed) == 3 and len(list(first.parent.iterdir())) == 3 and first.stat().st_mtime_ns == made


# --------------------------------------------------------------------------
# What ran against what was asked for


def test_a_device_the_cli_reports_otherwise_fails_loudly():
    with Rig() as rig:
        rig.run()
        before = rig.stored()
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.report_device = "cuda:0"
        raises(SystemExit, rig.run, "diarist-cli reports cuda:0", "implies vulkan:0", "it is not stored")
        assert rig.stored() == before and len(rig.runs()) == 1, "the stored run is untouched"


def test_a_data_root_that_keeps_the_old_package_fails_loudly():
    with Rig() as rig:
        rig.run()
        rig.scan_works = False
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        raises(SystemExit, rig.run, "runtime: ran", CUDA, "device: ran cuda:0")
        # The same backend, another build: only the content tells.
        R.ENGINE_DIR = Path(shutil.copytree(rig.root / "engine" / CUDA, rig.root / "new" / CUDA))
        put(R.ENGINE_DIR / "bin" / "ggml-cuda.dll", "a newer build")
        raises(SystemExit, rig.run, "runtime: ran", "expected")
        assert rig.stored()["identity"]["device"]["device"] == "cuda:0"


def test_another_model_than_asked_for_fails_loudly():
    with Rig() as rig:
        rig.patch(Rig, "model", lambda self, name, _real=Rig.model: _real(self, "nemotron-3.5" if name == "nemotron-en" else name))
        raises(SystemExit, rig.run, "asr model: ran")


def test_a_file_that_changes_during_the_run_fails_loudly():
    with Rig() as rig:
        rig.while_running = lambda: put(R.CLI, "cli build 2", OLD_S + 99)
        # The next session would run on the new build too, so nothing goes on.
        raises(SystemExit, lambda: rig.run(sessions="s1,s2"), "[s1]", "changed since", "cli.sha256")
        assert rig.runs() == [] and len(rig.transcribed) == 1


def test_a_run_without_a_logged_command_line_is_stored_but_never_reused():
    with Rig() as rig:
        rig.while_running = lambda: put(rig.root / "work" / "data" / "c" / "audio" / "m1" / "engine.log", "")
        rig.run()
        rig.run()
        assert len(rig.transcribed) == 2 and "run.commands: unknown" in rig.log


def test_logged_commands_undo_rusts_quoting():
    text = 'x\n$ "C:\\\\a b\\\\bin\\\\nemo-speech.exe" "transcribe" "C:\\\\M\u00fcller \\"q\\".wav" "--device" "vulkan:0" "--x=1"\n -> words\n'
    (exe, *args), = I.logged_commands(text)
    assert exe == r"C:\a b\bin\nemo-speech.exe" and args[1] == 'C:\\M\u00fcller "q".wav'
    assert I.flag_value(args, "--device") == "vulkan:0" and I.flag_value(args, "--x") == "1" and I.flag_value(args, "--y") is None


def test_the_vulkan_adapter_is_the_packages_own_word():
    with Rig() as rig:
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.adapter = AMD
        rig.run()
        m = rig.stored()
        assert m["identity"]["device"] == {"device": "vulkan:0", "adapter": AMD, "driver": "32.0.1.2"}
        assert m["identity"]["unknown"] == {}
        # nvidia-smi sampled the other card.
        assert m["vram_peak_delta_mib"] is None and m["vram_asr_peak_delta_mib"] is None and NVIDIA in m["vram_not_measured"]
        # The same package on the NVIDIA card is another device.
        rig.adapter = NVIDIA
        rig.run()
        m = rig.stored()
        assert len(rig.transcribed) == 2 and m["identity"]["device"]["driver"] == "610.88", "Windows' word for it is not used"
        assert m["vram_peak_delta_mib"] == 1400
        # An adapter neither tool lists: null and a reason, not the other card's driver.
        rig.adapter = "Intel Arc A770"
        rig.run("--force")
        m = rig.stored()
        assert m["identity"]["device"]["driver"] is None and "Intel Arc A770" in m["identity"]["unknown"]["device.driver"]


def test_the_cpu_package_has_no_gpu_driver_or_vram():
    with Rig() as rig:
        cpu = put(rig.root / "engine" / CUDA.replace("cuda", "cpu") / "bin" / "nemo-speech.exe", "cpu exe").parent.parent
        R.ENGINE_DIR = cpu
        rig.run()
        rig.run()
        m = rig.stored()
        assert len(rig.transcribed) == 1
        assert m["identity"]["device"] == {"device": "cpu", "adapter": "AMD Ryzen 9 5900X", "driver": "none (CPU)"}
        assert m["vram_peak_delta_mib"] is None and "CPU" in m["vram_not_measured"]


def test_secrets_in_the_environment_are_not_written_down():
    env = I.environment({"NEMO_SPEECH_API_KEY": "hunter2", "GGML_VK_VISIBLE_DEVICES": "1", "CUDA_PATH_V12_8": "C:\\x",
                         "NEMO_SPEECH_MODEL_DIR": "m", "VK_SDK_PATH": "C:\\VulkanSDK", "PATH": "p"})
    assert set(env) == {"NEMO_SPEECH_API_KEY", "GGML_VK_VISIBLE_DEVICES"} and env["GGML_VK_VISIBLE_DEVICES"] == "1"
    assert "hunter2" not in env["NEMO_SPEECH_API_KEY"]


# --------------------------------------------------------------------------
# The store


def files(d: Path) -> dict[str, bytes]:
    return {p.name: p.read_bytes() for p in d.iterdir() if p.is_file() and p.name != "metrics.json"}


def test_a_finished_run_stays_where_it_is_and_is_found_again():
    with Rig() as rig:
        rig.run()
        cuda = rig.folder()
        made = files(cuda)
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        # A file of the old run open in another program is no trouble.
        with open(cuda / "transcript.json", "rb"):
            rig.run()
        vulkan = rig.folder()
        assert vulkan != cuda and files(cuda) == made
        put(vulkan / "run.json", json.dumps({**rig.stored(), "finished": "2099-01-01T00:00:00"}))
        # Back to CUDA: no GPU time, and it is the current run again.
        R.ENGINE_DIR = rig.root / "engine" / CUDA
        rig.run()
        assert rig.transcribed == [CUDA, VULKAN] and rig.folder() == cuda
        assert "note: c/s1: using the run of" in rig.log and "a newer one, of 2099-01-01T00:00:00, is stored" in rig.log
        rig.run("--force")
        assert len(rig.transcribed) == 3 and len(rig.runs()) == 3 and files(cuda) == made


def test_an_interrupted_run_loses_nothing():
    with Rig() as rig:
        rig.run()
        before = rig.folder()

        def interrupt():
            raise KeyboardInterrupt

        rig.while_running = interrupt
        raises(KeyboardInterrupt, lambda: rig.run("--force"))
        assert rig.folder() == before and len(rig.runs()) == 1
        # Cut off while run.json was being written: not a finished run.
        half = I.new_run(R.session_dir("c", "s1"))
        put(half / "transcript.json", "{}")
        put(half / "run.json", '{"schema": 1, "status": "ok", "id')
        rig.run()
        assert rig.folder() == before and len(rig.transcribed) == 2


def test_two_processes_store_their_runs_side_by_side():
    with Rig() as rig:
        root, n = R.session_dir("c", "s1"), 8
        gate, errors = threading.Barrier(n), []

        def store(k):
            gate.wait()
            try:
                d = I.new_run(root)
                put(d / "transcript.json", str(k))
                I.finish_run(d, {"schema": 1, "status": "ok"})
            except BaseException as e:
                errors.append(e)

        threads = [threading.Thread(target=store, args=(k,)) for k in range(n)]
        for x in threads:
            x.start()
        for x in threads:
            x.join()
        assert not errors and sorted((m["dir"] / "transcript.json").read_text() for m in rig.runs()) == [str(k) for k in range(n)]


def test_the_current_run_does_not_depend_on_file_times_or_the_clock():
    # cp -r gives every run.json the time of the copy.
    with Rig() as rig:
        rig.run()
        rig.run("--force")
        now, before = rig.runs()

        def finished(m, when):
            put(m["dir"] / "run.json", json.dumps({**json.loads((m["dir"] / "run.json").read_text(encoding="utf-8")), "finished": when}))

        for order in ((now, before), (before, now)):
            for k, m in enumerate(order):
                os.utime(m["dir"] / "run.json", (OLD_S + k, OLD_S + k))
            assert rig.folder() == now["dir"]
        # --before is for the one command.
        finished(before, "2026-12-24T18:00:00")
        finished(now, "2026-12-24T19:00:00")
        rig.run("--metrics-only", "--before", "2026-12-24T18:30")
        assert "using the run of 2026-12-24T18:00:00; a newer one, of 2026-12-24T19:00:00" in rig.log
        assert rig.folder() == now["dir"]
        # The clock was set back before the second run: still the one made last, and a plain run agrees.
        finished(before, "2026-12-24T20:00:00")
        rig.run()
        assert rig.folder() == now["dir"] and "using the run of 2026-12-24T19:00:00; a newer one, of 2026-12-24T20:00:00" in rig.log
        # Without current.txt, or with one that names a deleted run: the newest by its own record.
        (now["dir"].parent / "current.txt").unlink()
        assert rig.folder() == before["dir"]
        put(now["dir"].parent / "current.txt", "20200101T000000-00000000\n")
        assert rig.folder() == before["dir"]
        # Edited by hand: a byte-order mark is no part of the name, and UTF-16 (`>` in PowerShell 5.1) stops nothing.
        (now["dir"].parent / "current.txt").write_text(now["dir"].name, encoding="utf-8-sig")
        assert rig.folder() == now["dir"]
        (now["dir"].parent / "current.txt").write_text(now["dir"].name, encoding="utf-16")
        assert rig.folder() == before["dir"]


def printed_command(rig, text: str) -> list[str]:
    """The arguments of the command run.py printed, as a shell would split them."""
    line, = (ln for ln in text.splitlines() if "uv run python -I run.py" in ln)
    args = shlex.split(line.split("run.py", 1)[1])
    known = ["--config", "c", "--sessions-file", str(rig.root / "sessions.toml"), "--configs-file", str(rig.root / "configs.toml")]
    assert all(x in args for x in known), args
    return args


def test_after_a_failed_or_interrupted_force_the_printed_command_does_only_the_rest():
    def again(rig, args):
        old, sys.argv = sys.argv, ["run.py", *args]
        rig.new_process()
        try:
            with contextlib.redirect_stderr(io.StringIO()):
                R.main()
        finally:
            sys.argv = old

    for stored in ("the same setup", "from before identities"):
        for what in ("fails", "is interrupted"):
            with Rig() as rig:
                rig.run(sessions="s1,s2")
                if stored != "the same setup":
                    rig.make_legacy("s1")
                    rig.make_legacy("s2")
                if what == "fails":
                    rig.fail = {"s2"}
                else:
                    def ctrl_c():
                        if len(rig.transcribed) == 4:
                            raise KeyboardInterrupt
                    rig.while_running = ctrl_c
                try:
                    rig.run("--force", sessions="s1,s2")
                    raise AssertionError("no error")
                except (SystemExit, KeyboardInterrupt) as e:
                    text = str(e) or rig.log
                assert "not transcribed: s2." in text, text
                rig.fail, rig.while_running = set(), lambda: None
                args = printed_command(rig, text)
                assert "--force" in args and "--transcribe-only" in args and args[args.index("--sessions") + 1] == "s2"
                again(rig, args)
                assert len(rig.transcribed) == 5, "s2 and nothing else"
                rig.run(sessions="s1,s2")
                assert len(rig.transcribed) == 5


def test_the_printed_command_names_the_variables_that_choose_the_engine():
    # Set for the one command only, they are gone when the printed one is pasted.
    with Rig() as rig:
        rig.patch(R.os, "environ", {**os.environ, "DIARIST_EVAL_ENGINE_DIR": "E:/x-vulkan"})
        rig.fail = {"s1"}
        try:
            rig.run("--force")
            raise AssertionError("no error")
        except SystemExit as e:
            text = str(e)
        assert "with these variables set, as now: " in text and "DIARIST_EVAL_ENGINE_DIR=E:/x-vulkan" in text, text
        assert "E:/x-vulkan" not in printed_command(rig, text)


def test_a_failed_session_is_reported_and_the_others_go_on():
    with Rig() as rig:
        rig.fail = {"s1"}
        raises(SystemExit, lambda: rig.run(sessions="s1,s2", report=True), "not transcribed: s1. The same command again")
        assert "[s1] FAILED, not stored: RuntimeError: diarist-cli transcribe failed" in rig.log
        assert rig.runs("s1") == [] and len(rig.runs("s2")) == 1
        report = (rig.root / "report.md").read_text(encoding="utf-8")
        assert "NOT in this report, their transcription failed: S1" in report and "1 of 1 sessions transcribed" in report
        rig.fail = set()
        rig.run(sessions="s1,s2")
        assert len(rig.transcribed) == 3, "only the failed one runs again"


def test_an_older_checkout_and_this_one_leave_each_others_runs_alone():
    # Before identities run.py read and wrote runs/<config>/<session>/ itself,
    # whatever was in it.
    with Rig() as rig:
        rig.run()
        ours, root = rig.folder(), R.session_dir("c", "s1")
        assert ours.parent == root and [p.name for p in root.iterdir() if p.is_file()] == ["current.txt"]
        assert rig.stored()["schema"] == 1
        rig.run("--force")
        rig.make_legacy(finished="2099-01-01T00:00:00")  # as if the older checkout had transcribed just now
        assert rig.folder() == root
        rig.run()
        assert len(rig.transcribed) == 2 and rig.folder() == ours and (root / "transcript.json").is_file()
        assert "a newer one, of 2099-01-01T00:00:00, is stored" in rig.log


def test_a_run_without_the_standalone_pass_serves_only_requests_without_it():
    with Rig() as rig:
        rig.run()
        rig.run("--no-diar-pass")
        assert len(rig.transcribed) == 1, "a run with the pass also has the transcript"
        rig.run("--force", "--no-diar-pass")
        assert len(rig.transcribed) == 2 and not (rig.folder() / "diarizer.rttm").exists()
        # The pass is asked for again: the first run has it, and comes back.
        report = rig.run(report=True)
        assert len(rig.transcribed) == 2
        assert "| S1 |" in report.split("## Standalone diarizer")[1].split("## Words")[0]


def test_an_older_diarizer_pass_is_not_scored_with_a_newer_run():
    with Rig() as rig:
        assert "| S1 | 1 | +0 | 10.0 |" in rig.run(report=True).split("## Standalone diarizer")[1].split("## Words")[0]
        report = rig.run("--force", "--no-diar-pass", report=True)
        assert not (rig.folder() / "diarizer.rttm").exists()
        # A folder an older run.py overwrote file by file.
        put(rig.folder() / "diarizer.rttm", "SPEAKER s1 1 0.000 1.000 <NA> <NA> 0 <NA> <NA>\n")
        for text in (report, rig.run("--metrics-only", report=True)):
            assert "| S1 |" not in text.split("## Standalone diarizer")[1].split("## Words")[0]


# --------------------------------------------------------------------------
# Runs from before identities, and --metrics-only


def test_a_plain_run_does_not_replace_runs_from_before_identities():
    # It used to start hours of GPU work, and the old baseline was gone from
    # --metrics-only.
    with Rig() as rig:
        rig.run(sessions="s1,s2")
        rig.make_legacy("s1")
        rig.make_legacy("s2")
        raises(SystemExit, lambda: rig.run(sessions="s1,s2"), "2 of the 2 sessions", "(s1, s2)", "Nothing was transcribed",
               "To transcribe all 2, 0 min of audio, about 0 min of GPU time", "--metrics-only",
               "--force --transcribe-only")
        assert len(rig.transcribed) == 2
        assert "2026-10-27" in rig.run("--metrics-only", sessions="s1,s2", report=True)
        rig.run("--force", sessions="s1,s2")
        rig.run(sessions="s1,s2")
        assert len(rig.transcribed) == 4
        assert "2026-10-27" not in rig.run("--metrics-only", sessions="s1,s2", report=True)
        assert "2026-10-27" in rig.run("--metrics-only", "--before", "2026-12-01", sessions="s1,s2", report=True)
        assert "note: c/s1: using the run of 2026-10-27T04:06:38; a newer one" in rig.log
        assert "2026-10-27" not in rig.run("--metrics-only", sessions="s1,s2", report=True), "--before is for one command"
        # The printed command names only what is missing.
        shutil.rmtree(rig.folder("s2"))
        try:
            rig.run("--no-diar-pass", sessions="s1,s2")
            raise AssertionError("not stopped")
        except SystemExit as e:
            args = printed_command(rig, str(e))
        assert args[args.index("--sessions") + 1] == "s2" and "--no-diar-pass" in args
        raises(SystemExit, lambda: rig.run("--before", "2026-12-01"), "--metrics-only")


def test_metrics_only_scores_any_stored_run_without_runtime_models_or_audio():
    with Rig() as rig:
        rig.run(sessions="s1,s2")
        rig.make_legacy("s1")
        # Nothing of the setup is left, as under WSL; and the config changed.
        shutil.rmtree(rig.root / "engine")
        shutil.rmtree(rig.models)
        rig.wav.unlink()
        R.CLI.unlink()
        rig.config(language="en-GB")
        report = rig.run("--metrics-only", sessions="s1,s2", report=True)
        assert len(rig.transcribed) == 2
        assert "0 of 2 sessions transcribed for this report; 2 from stored runs" in report
        assert "rescored as they are (`--metrics-only`)" in report
        assert "NOT this config as it stands now (stored -> now): language: en -> en-GB (S1, S2)" in report
        assert "rescoring a run made with other settings: language: en -> en-GB" in rig.log
        # The legacy run's package and device come from its engine.log.
        assert f"nemo-speech 0.2.0 (`{CUDA}`), device cuda:0, adapter and driver not recorded" in report


# --------------------------------------------------------------------------
# The report


def test_a_fresh_report_measures_speed():
    with Rig() as rig:
        report = rig.run(report=True)
        assert "- Inference: 1 of 1 sessions transcribed for this report\n" in report
        assert f"- Engine: nemo-speech 0.2.0 (`{CUDA}`, content `" in report
        assert f"device cuda:0, {NVIDIA}, driver 610.88" in report
        assert "- Speed, measured for this report on 1 of 1 sessions: " in report and "x real time" in report
        assert "| 1400 |" in report.split("## Words and speed")[1]


def test_a_reused_run_makes_no_speed_claim_and_names_its_own_engine():
    with Rig() as rig:
        rig.run()
        (rig.folder() / "run.json").write_text(json.dumps({**rig.stored(), "wall_s": 7200.0}), encoding="utf-8")
        report = rig.run(report=True)
        assert "0 of 1 sessions transcribed for this report; 1 from stored runs" in report
        assert "reused because audio, runtime" in report
        assert "- Speed: not measured, nothing was transcribed for this report" in report and "x real time" not in report
        assert "7200" not in report and "| 0.1" not in report and "| – | – | – | – |" in report.split("## Words and speed")[1]
        # Pointed at Vulkan, the report still describes the CUDA run it scores.
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        report = rig.run("--metrics-only", report=True)
        assert CUDA in report and VULKAN not in report and len(rig.transcribed) == 1


def test_mixed_means_two_recorded_values_that_differ():
    with Rig() as rig:
        rig.run(sessions="s1,s2")
        rig.make_legacy("s1")
        # The same package, from before adapter and driver were recorded.
        report = rig.run("--metrics-only", sessions="s1,s2", report=True)
        assert "- Engine: runtimes or devices not all recorded, possibly different." in report and "MIXED" not in report
        assert f"`{CUDA}`), device cuda:0, adapter and driver not recorded: S1" in report and "driver 610.88: S2" in report
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.run(sessions="s2")
        report = rig.run("--metrics-only", sessions="s1,s2", report=True)
        assert "- Engine: runtimes or devices MIXED." in report and VULKAN in report
    a = {"identity": {"runtime": {"sha256": "1" * 64}, "device": {"device": "cuda:0", "adapter": NVIDIA, "driver": "1"}}}
    b = json.loads(json.dumps(a))
    assert I.mix([a, b]) == "" == I.mix([a]) == I.mix([])
    b["identity"]["device"]["driver"] = None
    assert I.mix([a, b]) == "not all recorded, possibly different"
    b["identity"]["device"]["driver"] = "2"
    assert I.mix([a, b]) == "MIXED"


def test_only_what_was_transcribed_now_is_timed():
    with Rig() as rig:
        rig.run()
        (rig.folder() / "run.json").write_text(json.dumps({**rig.stored(), "wall_s": 7200.0}), encoding="utf-8")
        report = rig.run(sessions="s1,s2", report=True)
        assert "1 of 2 sessions transcribed for this report; 1 from stored runs" in report and "MIXED" not in report
        assert "measured for this report on 1 of 2 sessions" in report and "7200" not in report
        s1, s2 = (ln for ln in report.split("## Words and speed")[1].splitlines() if ln.startswith(("| S1", "| S2")))
        assert s1.endswith("| – | – | – | – |") and s2.endswith("| 1400 |")


def test_freshness_is_never_written_down():
    with Rig() as rig:
        rig.run(report=True)
        for name in ("run.json", "metrics.json"):
            doc = json.loads((rig.folder() / name).read_text(encoding="utf-8"))
            assert "fresh" not in json.dumps(doc) and "inference" not in doc, name
        doc = json.loads((rig.folder() / "metrics.json").read_text(encoding="utf-8"))
        assert doc["inference_finished"] == rig.stored()["finished"]


# --------------------------------------------------------------------------
# The other users of stored runs


def fleurs(rig, *langs) -> None:
    root = rig.root / "work" / "fleurs"
    rig.patch(R, "FLEURS", root)
    rig.patch(R, "edit_counts", lambda ref, hyp: {"ref_units": 1, "hyp_units": 0, "sub": 0, "del": 1, "ins": 0, "er": 1.0})
    for lang in langs:
        put(root / lang / "meta.json", '{"duration_s": 1.0}')
        put(root / lang / "refs.jsonl", '{"raw_transcription": "hello"}\n')
        shutil.copy(rig.wav, root / lang / "audio.wav")


def test_fleurs_runs_follow_the_same_rules():
    with Rig() as rig:
        fleurs(rig, "en")
        rig.run("--fleurs", "en")
        rig.run("--fleurs", "en")
        assert rig.transcribed == [CUDA]
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.run("--fleurs", "en", "--metrics-only")
        assert rig.transcribed == [CUDA]
        with contextlib.redirect_stderr(io.StringIO()):
            R.fleurs_report(rig.root / "f.md", {"c": {"asr": "nemotron-en"}})
        report = (rig.root / "f.md").read_text(encoding="utf-8")
        assert CUDA in report and VULKAN not in report and "historic" in report and "Transcribe s then" in report
        rig.run("--fleurs", "en")
        assert rig.transcribed == [CUDA, VULKAN] and "runtime.sha256" in rig.log
        rig.make_legacy("fleurs-en-given")
        for m in rig.runs("fleurs-en-given"):
            if m.get("identity"):
                shutil.rmtree(m["dir"])
        raises(SystemExit, lambda: rig.run("--fleurs", "en"), "fleurs-en-given", "Nothing was transcribed")


def test_fleurs_leaves_out_what_the_model_does_not_cover_and_goes_on_after_a_failure():
    with Rig() as rig:
        fleurs(rig, "en", "de", "fr")
        rig.run("--fleurs", "de,en")
        assert len(rig.transcribed) == 1 and "[fleurs-de-given] skipped: nemotron-en does not cover language de" in rig.log
        rig.config(asr="nemotron-3.5")
        rig.fail = {"fleurs-de-given"}
        raises(SystemExit, lambda: rig.run("--fleurs", "de,fr"), "not transcribed: fleurs-de-given. The same command again")
        assert len(rig.runs("fleurs-fr-given")) == 1 and "[fleurs-fr-given] WER" in rig.log
        try:
            rig.run("--fleurs", "de,fr", "--force")
            raise AssertionError("no error")
        except SystemExit as e:
            args = printed_command(rig, str(e))
        assert "--force" in args and args[args.index("--fleurs") + 1] == "de" and "--sessions" in args


def test_a_replay_is_made_again_when_what_imports_it_changes():
    with Rig() as rig:
        rig.run()
        source = R.session_dir("c", "s1").parent
        put(rig.root / "configs.toml", '[r]\nasr = "nemotron-en"\ndiarizer = "nemotron-3-diarization"\nlanguage = "en"\n'
                                       'punctuation = true\nreplay = "en"\n')
        binary, replays = put(rig.root / "diarist_core-1.exe", "test binary 1"), []

        def replay_test(cmd, **k):
            replays.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, f"test x ... meeting {len(replays)} (3 words from x, 1.0 min of audio)\n", "")

        rig.patch(G, "subprocess", types.SimpleNamespace(run=replay_test))
        rig.patch(G, "test_binary", lambda: binary)

        def go():
            a = types.SimpleNamespace(configs_file=rig.root / "configs.toml", config="r", source=[f"en={source}"], groups=None,
                                      sessions_file=rig.root / "sessions.toml", sessions="s1", force=False)
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                G.cmd_run(a)
            return err.getvalue()

        go()
        assert "replay cached" in go() and len(replays) == 1
        put(binary, "test binary 2", OLD_S + 60)
        assert "test_bin.sha256" in go() and len(replays) == 2
        tokenizer = rig.models / "horizon-labs" / "punctuation-restoration-small" / "tokenizer.json"
        put(tokenizer, "another tokenizer", OLD_S + 60)
        assert "models.punctuation.runtime_sha256" in go() and len(replays) == 3
        assert len(I.stored_runs(R.session_dir("r", "s1"))) == 3
        # Its report names the runtime the words came from, and when.
        meta = I.read_run(R.run_dir("r", "s1"))
        assert I.runtime_label(meta).startswith("words replayed from stored runs of nemo-speech 0.2.0") and NVIDIA in I.runtime_label(meta)
        assert I.made_on(meta) == I.made_on(rig.stored())


def test_metrics_only_refuses_a_replay_of_other_settings():
    # Replaying needs no GPU, so there is no reason to score an outdated one.
    with Rig() as rig:
        rig.config('replay = "en"\ngap_fill = { fill = "n35", g_s = 1.5 }')
        put(rig.folder() / "transcript.json", '{"segments": []}')
        put(rig.folder() / "hyp.rttm", "")
        put(rig.folder() / "run.json", json.dumps({
            "schema": 1, "status": "ok", "asr": "nemotron-en", "diarizer": "nemotron-3-diarization", "language": "en",
            "collapse_loops": True, "replay": "en", "gap_fill": {"fill": "n35", "g_s": 1.5}, "audio_s": 1.0}))
        assert "words replayed from stored runs of" in rig.run("--metrics-only", report=True)
        rig.config('replay = "en"\ngap_fill = { fill = "n35", g_s = 2.0 }')
        raises(SystemExit, lambda: rig.run("--metrics-only"), "nothing to score")
        assert "run gapfill.py again: gap_fill" in rig.log


def test_nemo_direct_asks_for_the_packages_device_and_records_it():
    with Rig() as rig:
        rig.patch(N, "MODELS_DIR", rig.models)
        calls = []

        def runtime(cmd, **k):
            calls.append([str(c) for c in cmd])
            return subprocess.CompletedProcess(cmd, 0, "", "")

        rig.patch(N, "subprocess", types.SimpleNamespace(run=runtime))
        for package, device in ((CUDA, "cuda:0"), (VULKAN, "vulkan:0")):
            rig.patch(N, "ENGINE_DIR", rig.root / "engine" / package)
            meta = N.run(rig.wav, "nemotron-en", rig.root / "out", None, True, "nemotron-3-diarization", [])
            assert I.flag_value(calls[-1], "--device") == device == meta["device"]
            assert package in I.runtime_label(meta) and NVIDIA in I.runtime_label(meta)


def test_the_analyses_name_the_runtimes_of_the_runs_they_read():
    with Rig() as rig:
        rig.patch(L, "RUNS", rig.root / "work" / "runs")
        rig.patch(P, "EVAL_DIR", rig.root)
        rig.run(sessions="s1")
        R.ENGINE_DIR = rig.root / "engine" / VULKAN
        rig.run(sessions="s2")
        a = types.SimpleNamespace(sessions_file=rig.root / "sessions.toml", configs="c", sessions="s1,s2", clean_timing=None,
                                  groups=None, pool=None, long="s2", base_n35="x", base_en="x", base="c", g_configs="c=1.0",
                                  stop_after_pick=True)

        def phase(_):
            old, sys.argv = sys.argv, ["phase.py", "--base", "c", "--configs", "c", "--sessions", "s1,s2"]
            try:
                P.main()
            finally:
                sys.argv = old

        class Out(io.StringIO):
            def reconfigure(self, **k):
                pass

        for fn in (L.cmd_baseline, L.cmd_compare, L.cmd_table, G.cmd_rule, phase):
            out = Out()
            with contextlib.redirect_stdout(out):
                fn(a)
            text = out.getvalue()
            assert "historic" in text and "MIXED" in text and CUDA in text and VULKAN in text, fn
            assert "runtimes MIXED" in text or fn is not L.cmd_table


def test_levers_does_not_pool_speeds_of_different_runtimes():
    def meta(device):
        return {"asr_wall_s": 10.0, "audio_s": 600.0, "engine_version": "0.2.0", "device": device, "finished": "2026-10-27T04:06:38"}

    m = {"audio_s": 600.0}
    assert L._pool([(m, meta("cuda:0"), True), (m, meta("cuda:0"), True)])["xrt"] == 60.0
    assert L._pool([(m, meta("cuda:0"), True), (m, meta("vulkan:0"), True)])["xrt"] is None
    note, = I.stored_runs_note({"a/s1": meta("cuda:0"), "b/s1": meta("vulkan:0")})
    assert "made 2026-10-27" in note and "historic" in note and "MIXED" in note and "vulkan:0" in note
    note, = I.stored_runs_note({"a/s1": meta("cuda:0"), "b/s1": meta("cuda:0")})
    assert "MIXED" not in note and "adapter and driver not recorded" in note


if __name__ == "__main__":
    for name, fn in list(globals().items()):
        if name.startswith("test_") and callable(fn):
            fn()
            print(f"ok {name}")
