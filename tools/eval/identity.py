"""What a run was made with and where it is stored, for run.py, gapfill.py and
nemo_direct.py and for everything that reports a stored run (levers.py,
phase.py). Needs the standard library only.

A run's words follow from its audio, the runtime build, the diarist-cli build,
the model files, the settings, the environment the runtime inherits and the
device. `identity` in run.json holds all of them, and a stored run stands in for
a transcription only when diff() finds no difference. Three rules:

- Content, not names. Files are compared by SHA-256 (audio by its samples) and
  paths are left out, so a copy of the same package elsewhere is the same
  runtime, and another build under the same folder name is not. Where the files
  were goes to `identity_info`, which nothing compares.
- Unknown is not equal. A field nobody could read is null with its reason under
  `unknown`, and an unknown field on either side is a difference. A plain run
  that cannot read one now stops before the GPU (run.py cached).
- The device comes from the package: its backend gives the `--device` value
  diarist-core passes (crates/core/src/models/device.rs), and the adapter behind
  it is what the package's own `nemo-speech --json doctor` calls CUDA0 or
  Vulkan0 in the same environment. The driver version is nvidia-smi's when it
  lists an adapter of that name; Windows' (Win32_VideoController) is asked only
  about adapters that are not NVIDIA's. A Vulkan run is never put down to the
  NVIDIA card because nvidia-smi happens to list one.

A finished run stays where it was made, in a folder of its own under
runs/<config>/<session>. Runs from before identities are files directly in that
session folder, the only place older checkouts look, so those never touch the
others. Readers take the current run (stored_runs), the one last made or reused.
"""

from __future__ import annotations

import datetime as dt
import functools
import hashlib
import itertools
import json
import os
import re
import subprocess
import sys
import uuid
import wave
from pathlib import Path, PureWindowsPath

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gpu  # noqa: E402
from common import sha256_file  # noqa: E402

# Raise when the meaning of a field changes: runs of another version are not
# comparable and are transcribed again.
VERSION = 1
# run.json's own format. Not raised for identities: run.py from before them
# takes only 1 and writes over anything else.
RUN_SCHEMA = 1


# --------------------------------------------------------------------------
# Hashes


@functools.lru_cache(maxsize=None)
def _digest(read, path: str, size: int, mtime_ns: int) -> str:
    return read(Path(path))


def file_sha256(path: Path, read=sha256_file) -> str:
    """SHA-256 of a file, read once per process while its size and mtime stay."""
    st = path.stat()
    return _digest(read, os.path.abspath(path), st.st_size, st.st_mtime_ns)


def _pcm_sha256(path: Path) -> str:
    try:
        with wave.open(str(path), "rb") as w:
            h = hashlib.sha256(repr((w.getnchannels(), w.getsampwidth(), w.getframerate())).encode())
            while block := w.readframes(1 << 20):
                h.update(block)
            return h.hexdigest()
    except (wave.Error, EOFError):  # PCM in another container
        return sha256_file(path)


def audio_sha256(path: Path) -> str:
    """SHA-256 of a WAV's format and samples. Its header also names the ffmpeg
    version that wrote it, which changes no word."""
    return file_sha256(path, _pcm_sha256)


def combined_sha256(files: dict[str, str]) -> str:
    """One hash over {name: SHA-256}."""
    return hashlib.sha256("".join(f"{n}\0{h}\n" for n, h in sorted(files.items())).encode()).hexdigest()


def with_content(value: str) -> str:
    """An argument or variable, with the hash of the file or folder it names
    (`path` or `--flag=path`): the path does not show that a word list was
    edited. Files named inside that file are not followed."""
    for p in (value, value.partition("=")[2]):
        if os.path.isfile(p):
            digest = file_sha256(Path(p))
        elif os.path.isdir(p):
            digest = combined_sha256({f.relative_to(p).as_posix(): file_sha256(f) for f in Path(p).rglob("*") if f.is_file()})
        else:
            continue
        return f"{value} [content {digest[:16]}]"
    return value


# --------------------------------------------------------------------------
# The runtime package

BACKEND_DEVICE = {"cuda": "cuda:0", "vulkan": "vulkan:0", "cpu": "cpu"}


def engine_exe(engine_dir: Path) -> Path | None:
    for name in ("nemo-speech.exe", "nemo-speech"):
        if (engine_dir / "bin" / name).is_file():
            return engine_dir / "bin" / name
    return None


def runtime_files(engine_dir: Path) -> dict[str, str]:
    """{file name: SHA-256} of the executables and DLLs in the package's bin."""
    exe = engine_exe(engine_dir)
    if exe is None:
        raise SystemExit(
            f"{engine_dir} holds no bin/nemo-speech.exe: DIARIST_EVAL_ENGINE_DIR must name one runtime package"
        )
    return {
        p.name.lower(): file_sha256(p)
        for p in sorted(exe.parent.iterdir())
        if p.is_file() and (p == exe or p.suffix.lower() in (".exe", ".dll", ".so"))
    }


def runtime_env(engine_dir: Path, models_dir: Path | None = None) -> dict[str, str]:
    """The environment diarist-core gives the runtime
    (crates/core/src/engine/process.rs): everything inherited, the package's
    bin first on a reduced PATH, and the model folder."""
    env = dict(os.environ)
    root = os.environ.get("SystemRoot", r"C:\Windows")
    env["PATH"] = f"{engine_dir / 'bin'};{root}\\System32;{root}"
    if models_dir is not None:
        env["NEMO_SPEECH_MODEL_DIR"] = str(models_dir)
    return env


def run_doctor(engine_dir: Path) -> dict:
    """`nemo-speech --json doctor` (a second or two, initialises the backend)."""
    exe = engine_exe(engine_dir)
    p = subprocess.run(
        [str(exe), "--json", "doctor"], capture_output=True, text=True, encoding="utf-8", errors="replace",
        env=runtime_env(engine_dir), stdin=subprocess.DEVNULL, timeout=60,
    )
    if p.returncode != 0:
        raise RuntimeError(f"exit code {p.returncode}: {(p.stderr or '').strip()[-200:]}")
    a, b = p.stdout.find("{"), p.stdout.rfind("}")
    return json.loads(p.stdout[a:b + 1])


@functools.lru_cache(maxsize=None)
def doctor(engine_dir: Path) -> dict | str:
    """The package's doctor report, asked for once per process; the reason as
    text when there is none."""
    try:
        return run_doctor(engine_dir)
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as e:
        return f"nemo-speech doctor failed: {e}"


def backend_of(engine_dir: Path, engines: list[dict], report: dict | str) -> str | None:
    """The package's backend as diarist-core's scan decides it: the manifest
    entry of that folder name, else the name's suffix, else the doctor's
    `features.backend_*`."""
    name = engine_dir.name
    entry = next((e for e in engines if e.get("name") == name), None)
    if entry and entry.get("backend"):
        return entry["backend"]
    suffix = re.split(r"[-_]", name.strip())[-1].lower()
    if suffix in BACKEND_DEVICE:
        return suffix
    features = report.get("features") or {} if isinstance(report, dict) else {}
    for b in ("cuda", "vulkan"):
        if features.get(f"backend_{b}"):
            return b
    if any(k.startswith("backend_") for k in features) and not features.get("backend_metal"):
        return "cpu"
    return None


@functools.lru_cache(maxsize=None)
def driver_of(adapter: str) -> tuple[str | None, str]:
    """(driver version, ""), or (None, why not)."""
    nvidia = {g["driver"] for g in gpu.nvidia_adapters() if g["name"] == adapter}
    # Windows spells an NVIDIA driver another way (32.0.16.1088 for 610.88), so
    # with it one failure of nvidia-smi would make the same card another device.
    windows = {g["driver"] for g in gpu.windows_adapters()
               if g["name"] == adapter and g["driver"] and "NVIDIA" not in f"{g['name']} {g.get('vendor')}".upper()}
    for found in (nvidia, windows):
        if len(found) == 1:
            return found.pop(), ""
    return None, (f"nvidia-smi names none for {adapter!r}, and Windows is asked only about adapters that are not NVIDIA's"
                  if "NVIDIA" in adapter.upper() else f"neither nvidia-smi nor Windows names one for {adapter!r}")


def runtime_identity(engine_dir: Path, engines: list[dict]) -> tuple[dict, dict, dict, dict]:
    """(runtime, device, unknown, info) of a package; runs its doctor once."""
    files = runtime_files(engine_dir)
    content = combined_sha256(files)
    report = doctor(engine_dir)
    backend = backend_of(engine_dir, engines, report)
    unknown: dict[str, str] = {}
    if backend is None:
        unknown["runtime.backend"] = "neither the manifest, the folder name nor the doctor report tells it"
    device = BACKEND_DEVICE.get(backend or "", "auto")
    adapter = driver = None
    if isinstance(report, str):
        unknown["device.adapter"] = report
    else:
        wanted = "cpu" if backend == "cpu" else device.replace(":", "")
        row = next((d for d in report.get("devices") or [] if str(d.get("name", "")).lower() == wanted), None)
        if row is None:
            unknown["device.adapter"] = f"the package's doctor lists no {wanted} device"
        else:
            adapter = str(row.get("description", "")).strip()
    if backend == "cpu":
        driver = "none (CPU)"
    elif adapter is None:
        unknown["device.driver"] = "the adapter is not known"
    else:
        driver, why = driver_of(adapter)
        if driver is None:
            unknown["device.driver"] = why
    version = report.get("version") if isinstance(report, dict) else None
    if not version:
        m = re.search(r"\d+(?:\.\d+)+", engine_dir.name)
        version = m.group(0) if m else None
    info = {"folder": engine_dir.name, "dir": str(engine_dir), "version": version, "files": files}
    return ({"sha256": content, "backend": backend}, {"device": device, "adapter": adapter, "driver": driver}, unknown, info)


def vram_note(device: dict, backend: str | None) -> str | None:
    """Why nvidia-smi's memory reading (its first GPU) is not this run's, or
    None when it is."""
    if backend == "cpu":
        return "a CPU run uses no GPU memory"
    if backend == "cuda":
        return None
    first = next(iter(gpu.nvidia_adapters()), None)
    if first is None:
        return "no nvidia-smi: VRAM is sampled on NVIDIA GPUs only"
    if device["adapter"] != first["name"]:
        return f"nvidia-smi samples {first['name']}, the run was on {device['adapter'] or 'an adapter nobody named'}"
    return None


# --------------------------------------------------------------------------
# Models


def manifest_dir(entry: dict, models_dir: Path) -> Path:
    """The folder a manifest model lands in (ModelEntry::dest_dir)."""
    if entry.get("dir"):
        return models_dir / Path(*re.split(r"[\\/]", entry["dir"]))
    if entry.get("direct"):
        return models_dir / "user"
    return models_dir / Path(*entry["repo"].split("/")) / entry["revision"]


def model_file(name: str, models_dir: Path, models: list[dict]) -> tuple[Path | None, str]:
    """The file `diarist-cli models select` takes for `name`: a manifest name
    (in the manifest's folder, else the one file of that name), a file name or
    its stem. (None, why) when there is not exactly one."""
    if Path(name).is_absolute() and Path(name).is_file():
        return Path(name), ""
    entry = next((m for m in models if m["name"].lower() == name.lower()), None)
    if entry:
        p = manifest_dir(entry, models_dir) / Path(*entry["file"].split("/"))
        if p.is_file():
            return p, ""
        names = {p.name.lower()}
    else:
        names = {name.lower(), f"{name.lower()}.gguf", f"{name.lower()}.onnx"}
    hits = [p for p in models_dir.rglob("*") if p.suffix.lower() in (".gguf", ".onnx") and p.name.lower() in names]
    if len(hits) == 1:
        return hits[0], ""
    return None, f"{len(hits)} files for model {name!r} under {models_dir}"


def model_identity(role: str, name: str, models_dir: Path, models: list[dict]) -> tuple[dict, dict, dict]:
    """(identity, unknown, info) of one model: its file, the `.meet.json` that
    overrides what the scan reads from it, and for punctuation also the
    tokenizer and the ONNX Runtime DLL in the model's folder."""
    path, why = model_file(name, models_dir, models)
    if path is None:
        return {"name": name, "sha256": None, "sidecar_sha256": None}, {f"models.{role}.sha256": why}, {"path": None}
    side = path.with_name(path.name + ".meet.json")
    out = {"name": name, "sha256": file_sha256(path), "sidecar_sha256": file_sha256(side) if side.is_file() else None}
    unknown = {}
    if role == "punctuation":
        # The model's folder is the nearest one that has the tokenizer, and
        # the ONNX Runtime DLL sits in it (PunctSpec::model_root, find_runtime).
        entry = next((m for m in models if m["name"].lower() == name.lower()), {})
        tokenizer = (entry.get("punctuation") or {}).get("tokenizer") or "tokenizer.json"
        root = next((d for d in list(path.parents)[:4] if (d / tokenizer).is_file()), None)
        dlls = sorted(root.glob("*.dll")) if root else []
        out["runtime_sha256"] = None
        if dlls:
            out["runtime_sha256"] = combined_sha256({p.name.lower(): file_sha256(p) for p in [root / tokenizer, *dlls]})
        else:
            unknown["models.punctuation.runtime_sha256"] = f"no {tokenizer} with an ONNX Runtime DLL beside it"
    return out, unknown, {"path": str(path)}


# --------------------------------------------------------------------------
# Environment and data root

# diarist-core clears nothing but PATH before it starts the runtime.
# NEMO_SPEECH_<CONFIG_KEY> sets any configuration key and GGML_* switches
# kernels (the package's docs/development/diagnostics.md).
ENV_PREFIXES = ("NEMO_SPEECH_", "GGML_", "CUDA_", "VK_", "LLAMA_", "OMP_", "KMP_", "ORT_")
# Set by diarist-core itself; the install folders of the CUDA toolkit and the
# Vulkan SDK, which the reduced PATH keeps out; and where the driver caches
# compiled kernels.
ENV_IGNORED = ("NEMO_SPEECH_MODEL_DIR", "CUDA_PATH", "CUDA_HOME", "CUDA_CACHE_", "VK_SDK_PATH")
SECRET = re.compile(r"KEY|TOKEN|SECRET|PASSWORD")


def environment(env: dict[str, str] | None = None) -> dict[str, str]:
    """The inherited variables that reach the runtime and can change its output,
    with_content()."""
    out = {}
    for k, v in sorted((os.environ if env is None else env).items()):
        k = k.upper()
        if k.startswith(ENV_PREFIXES) and not k.startswith(ENV_IGNORED):
            v = with_content(v)
            out[k] = f"sha256:{hashlib.sha256(v.encode()).hexdigest()[:16]}" if SECRET.search(k) else v
    return out


# Settings a file import reads that run.py does not write itself (they are
# absent, the app's defaults, unless someone changed the scratch root).
IMPORT_SETTINGS = ("engine.file_lookahead", "engine.file_diar_preset", "engine.low_vram", "transcript.punctuation_threads")
# Files that replace or extend what is compiled into diarist-cli.
OVERLAYS = ("manifests/models.json", "manifests/engine.json", "manifests/languages.json", "models.user.json",
            "languages.user.json")


def data_root_state(data: Path) -> dict:
    """What a config's scratch data root changes about a run."""
    import sqlite3

    out: dict = {}
    if (data / "diarist.db").is_file():
        con = sqlite3.connect(data / "diarist.db")
        try:
            rows = con.execute("SELECT key, value FROM settings").fetchall()
        finally:
            con.close()
        out.update({k: v for k, v in rows if k in IMPORT_SETTINGS})
    out.update({f: file_sha256(data / f) for f in OVERLAYS if (data / f).is_file()})
    return out


# --------------------------------------------------------------------------
# Comparing


def flatten(d: dict, prefix: str = "") -> dict[str, object]:
    out: dict[str, object] = {}
    for k, v in d.items():
        if isinstance(v, dict) and v:
            out.update(flatten(v, f"{prefix}{k}."))
        elif not isinstance(v, dict):
            out[f"{prefix}{k}"] = v
    return out


_ABSENT = object()


def diff(stored: dict, want: dict) -> list[tuple[str, object, object]]:
    """The fields in which two identities differ, as (field, stored, wanted).
    A field either side marks unknown differs, whatever its value."""
    a = flatten({k: v for k, v in stored.items() if k != "unknown"})
    b = flatten({k: v for k, v in want.items() if k != "unknown"})
    ua, ub = stored.get("unknown") or {}, want.get("unknown") or {}
    out = []
    for k in sorted({*a, *b, *ua, *ub}):
        x, y = a.get(k, _ABSENT), b.get(k, _ABSENT)
        if x is _ABSENT or y is _ABSENT or x != y or k in ua or k in ub:
            out.append((k, f"unknown ({ua[k]})" if k in ua else None if x is _ABSENT else x,
                        f"unknown ({ub[k]})" if k in ub else None if y is _ABSENT else y))
    return out


def show(v: object) -> str:
    if v is None:
        return "none"
    if isinstance(v, str) and re.fullmatch(r"[0-9a-f]{64}", v):
        return v[:12]
    return v if isinstance(v, str) else json.dumps(v)


def explain(differences: list[tuple[str, object, object]]) -> str:
    return "; ".join(f"{k}: {show(a)} -> {show(b)}" for k, a, b in differences)


# --------------------------------------------------------------------------
# What a run says it did: engine.log


def logged_commands(text: str) -> list[list[str]]:
    """The runtime command lines diarist-core wrote to an engine.log
    (`$ "<exe>" "<arg>" ...`, Rust's debug quoting), executable first."""
    def plain(a: str) -> str:
        return re.sub(r"\\(?:u\{([0-9a-f]+)\}|(.))", lambda m: chr(int(m[1], 16)) if m[1] else m[2], a)

    return [
        [plain(a) for a in re.findall(r'"((?:[^"\\]|\\.)*)"', ln)]
        for ln in text.splitlines() if ln.startswith('$ "')
    ]


def flag_value(args: list[str], flag: str) -> str | None:
    """The value of the last `flag V` or `flag=V` in args."""
    out = None
    for i, a in enumerate(args):
        if a == flag and i + 1 < len(args):
            out = args[i + 1]
        elif a.startswith(flag + "="):
            out = a[len(flag) + 1:]
    return out


def ran_otherwise(commands: list[list[str]], want: dict) -> list[str]:
    """How the logged commands differ from the identity a run was started
    with: another package, model or device. diarist-cli runs what its data
    root has selected, which need not be what the harness asked for."""
    out = []

    def check(what: str, got: str | None, wanted: str | None, where: str) -> None:
        if wanted is not None and got != wanted:
            out.append(f"{what}: ran {show(got)} ({where}), expected {show(wanted)}")

    def content(path: str | None) -> str | None:
        return file_sha256(Path(path)) if path and Path(path).is_file() else None

    for exe, *args in commands:
        verb = args[0] if args else ""
        folder = Path(exe).parent.parent
        ran = combined_sha256(runtime_files(folder)) if engine_exe(folder) else None
        check("runtime", ran, want["runtime"]["sha256"], str(folder))
        device = flag_value(args, "--device")
        check("device", device, want["device"]["device"], f"--device of {verb}")
        models = want["models"]
        for flag, role in {"transcribe": (("--model", "asr"), ("--diar-model", "diarizer")),
                           "diarize": (("--model", "diarizer"),)}.get(verb, ()):
            path = flag_value(args, flag)
            if path is not None and models.get(role):
                check(f"{role} model", content(path), models[role]["sha256"], path)
    return list(dict.fromkeys(out))


# --------------------------------------------------------------------------
# The store: runs/<config>/<session>/<when it started>-<random>


def new_run(folder: Path) -> Path:
    """A new folder in a session folder for one run. The run is finished when
    its run.json is written, last; without one it is a run that failed."""
    d = folder / f"{dt.datetime.now():%Y%m%dT%H%M%S}-{uuid.uuid4().hex[:8]}"
    d.mkdir(parents=True)
    return d


def read_run(d: Path) -> dict | None:
    """run.json of the finished run in folder d, plus `dir` (d) and, for a run
    without an identity, `legacy`: the package folder and device its engine.log
    names."""
    try:
        meta = json.loads((d / "run.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if meta.get("status") != "ok" or meta.get("schema") != RUN_SCHEMA or not (d / "transcript.json").is_file():
        return None
    meta["dir"] = d
    if not meta.get("identity"):
        try:
            commands = logged_commands((d / "engine.log").read_text(encoding="utf-8", errors="replace"))
        except OSError:
            commands = []
        if commands:
            meta["legacy"] = {"folder": PureWindowsPath(commands[0][0]).parent.parent.name,
                              "device": flag_value(commands[0], "--device")}
    return meta


def finished(meta: dict) -> str:
    return str(meta.get("finished") or "")


def stored_runs(folder: Path) -> list[dict]:
    """The finished runs of a session folder (read_run), the current one first
    and then the newest. The current run is the one current.txt names (select),
    else the newest by its own record: file times change when a folder is copied."""
    try:
        name = (folder / "current.txt").read_text(encoding="utf-8-sig").strip()
    except (OSError, UnicodeDecodeError):  # none, or edited by hand and saved as UTF-16
        name = None
    found = [m for f in [folder / "run.json", *folder.glob("*/run.json")] if (m := read_run(f.parent))]
    return sorted(found, key=lambda m: (m["dir"].name == name, finished(m)), reverse=True)


def select(d: Path) -> None:
    """Makes the run in folder d the current one of its session."""
    (d.parent / "current.txt").write_text(d.name + "\n", encoding="utf-8")


def finish_run(d: Path, meta: dict) -> None:
    """Writes run.json, which makes the run in folder d a finished one."""
    (d / "run.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    select(d)


@functools.lru_cache(maxsize=None)
def say_once(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


def note_newer(meta: dict, runs: list[dict]) -> None:
    """Says so, once, when `meta` is not the newest of the stored runs."""
    newest = max(runs, key=finished)
    if finished(newest) > finished(meta):
        say_once(f"note: {meta.get('config')}/{meta.get('session')}: using the run of {finished(meta) or 'an unrecorded date'}; "
                 f"a newer one, of {finished(newest)}, is stored")


def current(folder: Path) -> Path:
    """The folder of the current run of a session folder; the session folder
    itself when it has none."""
    runs = stored_runs(folder)
    if not runs:
        return folder
    note_newer(runs[0], runs)
    return runs[0]["dir"]


# --------------------------------------------------------------------------
# Describing stored runs


def runtime_facts(meta: dict) -> dict:
    """Runtime and device of a run.json, None where it was not recorded. Runs
    from before identities have the version, often the device, and with their
    engine.log (`legacy`, read_run) the package's folder name."""
    ident, info = meta.get("identity") or {}, (meta.get("identity_info") or {}).get("runtime") or {}
    if meta.get("replay") and meta.get("source_identity"):
        ident, info = meta["source_identity"], (meta.get("source_identity_info") or {}).get("runtime") or {}
    legacy = meta.get("legacy") or {}
    dev = ident.get("device") or {}
    return {
        "version": meta.get("engine_version") or info.get("version"),
        "folder": info.get("folder") or legacy.get("folder"),
        "sha256": (ident.get("runtime") or {}).get("sha256"),
        "device": dev.get("device") or meta.get("device") or legacy.get("device"),
        "adapter": dev.get("adapter"),
        "driver": dev.get("driver"),
    }


def runtime_key(meta: dict) -> tuple:
    """Two runs with the same key ran on the same runtime and device, as far
    as was recorded. The folder name counts only without a content hash."""
    f = runtime_facts(meta)
    return (f["sha256"] or f["folder"], f["sha256"] is not None, f["version"], f["device"], f["adapter"], f["driver"])


def runtime_label(meta: dict) -> str:
    f = runtime_facts(meta)
    where = [f"`{f['folder']}`" if f["folder"] else "package not recorded"]
    if f["sha256"]:
        where.append(f"content `{f['sha256'][:12]}`")
    missing = [n for n in ("adapter", "driver") if not f[n]]
    parts = [
        f"nemo-speech {f['version'] or '(version not recorded)'} ({', '.join(where)})",
        f"device {f['device'] or 'not recorded'}",
        *([f["adapter"]] if f["adapter"] else []),
        *([f"driver {f['driver']}"] if f["driver"] else []),
        *([" and ".join(missing) + " not recorded"] if missing else []),
    ]
    return ("words replayed from stored runs of " if meta.get("replay") else "") + ", ".join(parts)


def made_on(meta: dict) -> str:
    """When the inference ran, to the minute. For replayed words that is the
    run they came from, not the replay."""
    if meta.get("replay") and not meta.get("source_finished"):
        return "date not recorded"
    return str(meta.get("source_finished") or meta.get("finished") or "").replace("T", " ")[:16] or "date not recorded"


def made_day(meta: dict) -> str | None:
    day = made_on(meta)[:10]
    return day if day[:1].isdigit() else None


def mix(metas: list[dict]) -> str:
    """How the runtimes and devices of these runs relate: "" when they recorded
    the same, "MIXED" when two of them recorded different values, else that
    some did not record all."""
    seen = [runtime_facts(m) for m in {runtime_key(m): m for m in metas}.values()]
    if len(seen) <= 1:
        return ""

    def contradict(a: dict, b: dict) -> bool:
        package = "sha256" if a["sha256"] and b["sha256"] else "folder"
        return any(a[k] and b[k] and a[k] != b[k] for k in (package, "version", "device", "adapter", "driver"))

    if any(contradict(a, b) for a, b in itertools.combinations(seen, 2)):
        return "MIXED"
    return "not all recorded, possibly different"


def by_runtime(metas: dict[str, dict]) -> dict[str, list[str]]:
    """{runtime_label: names of the runs} for {name: run.json}."""
    groups: dict[tuple, list[str]] = {}
    for name, m in metas.items():
        groups.setdefault(runtime_key(m), []).append(name)
    return {runtime_label(metas[names[0]]): names for names in groups.values()}


def stored_runs_note(metas: dict[str, dict]) -> list[str]:
    """A paragraph for a table over stored runs ({name: run.json}): when they were
    made and on what, and a warning when it is not one runtime and device."""
    if not metas:
        return []
    dates = sorted(d for d in map(made_day, metas.values()) if d)
    span = "on unrecorded dates" if not dates else dates[0] if dates[0] == dates[-1] else f"{dates[0]} to {dates[-1]}"
    out = [f"Stored runs, made {span}: nothing was transcribed for this output, so any speed or VRAM in it is historic."]
    if how := mix(list(metas.values())):
        out.append(f"Runtimes or devices {how}: differences between these runs may not be the config's alone.")
    out += [f"- {label}: {len(names)} runs" + (f" ({', '.join(names)})" if len(names) <= 4 else "")
            for label, names in by_runtime(metas).items()]
    return ["\n".join(out)]
