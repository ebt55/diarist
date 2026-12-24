"""Build the two-channel fixture of the live test `ships_two_distinct_channels`
(crates/core/tests/live_ws_gpu.rs): system.wav, mic.wav and fixture.json.

  python -I make.py --out <folder> [--seconds 60]
  python -I make.py --out <folder> --seconds 1800     (the 30-minute soak)

Both WAVs are 16 kHz mono PCM16 of exactly `--seconds`. fixture.json lists
what is said on each channel, by whom, and when the middle of each word is.

System is real speech: passages of the AMI meeting ES2002a (CC BY 4.0,
https://groups.inf.ed.ac.uk/ami/corpus/), fetched by tools/eval/ami_fetch.py,
cut only where nobody speaks and played at their own level. Synthetic voices
would say nothing about the `spk_N` tags: the diarizer is trained on people.
Mic is one synthetic voice (Windows' offline Microsoft David) reading
numbered sentences, no two alike. Between speech both channels are exact
digital silence, which the test dithers as the app does.

The minute: System speaks alone, Mic joins over it, Mic speaks alone in each
pause of System, System speaks alone again, and both end together, half a
second before the audio does, so the last words come out only when the
session is closed. A longer fixture has more passages in the same pattern.

Only the phrases in SCORED count for recall and speaker tags. They are the
stretches of 8 or more words by one person, nobody else speaking, of which
four file runs of nemo-speech 0.2.0 (Nemotron EN and 3.5, each at lookahead 1
and 13) recognised at least 80 percent: 96, 94, 97 and 94 percent over all 82,
with 99.9 percent or more of the words on the right speaker. A live run does
less well on some: of "Hi I'm David and I'm supposed to be an industrial" the
EN model gave half in four of five healthy runs, on CUDA as on Vulkan. The
test allows for that. The rest of what is heard is listed with `"scored":
false`.

Python's standard library only. Nothing is downloaded and nothing plays.
"""

from __future__ import annotations

import argparse
import array
import json
import math
import os
import subprocess
import sys
import tempfile
import wave
from pathlib import Path

RATE = 16_000
SAMPLES = Path(__file__).resolve().parents[2] / "data" / "samples"
AMI_WAV = "ES2002a.Mix-Headset.wav"
AMI_REF = "ES2002a.ref.seglst.jsonl"

# The passages (AMI seconds) of the first minute, and the one every fixture
# ends with. The rest of the meeting is cut by `passages` as length asks.
INTRO = (67.45, 89.00)  # four people introduce themselves
MONOLOGUE = (777.85, 792.00)  # one person, 13 s
TAIL = (1009.90, 1019.50)  # ends "... instructions emailed to you I guess"

SCORED = [
    (67.55, 74.42), (77.44, 80.21), (95.40, 101.76), (113.48, 118.64),
    (123.52, 128.23), (128.23, 132.03), (142.66, 147.92), (147.92, 155.26),
    (155.26, 161.45), (161.45, 166.48), (216.87, 221.72), (221.72, 226.96),
    (226.96, 231.87), (231.87, 238.18), (238.18, 242.41), (285.96, 292.94),
    (301.14, 303.58), (323.18, 327.10), (328.76, 333.47), (342.42, 346.85),
    (355.27, 359.27), (360.21, 364.92), (373.30, 376.27), (394.87, 400.76),
    (400.76, 405.71), (405.71, 413.77), (415.00, 422.22), (425.56, 430.79),
    (433.83, 439.76), (472.41, 477.18), (477.18, 483.56), (489.23, 495.00),
    (509.26, 514.00), (531.93, 538.19), (548.28, 553.08), (558.44, 564.80),
    (577.14, 580.21), (591.00, 596.78), (604.08, 608.72), (608.72, 615.31),
    (655.45, 660.07), (662.11, 664.77), (665.95, 672.29), (681.66, 687.31),
    (692.42, 695.91), (711.43, 716.04), (716.04, 721.44), (723.24, 727.01),
    (753.67, 758.37), (758.37, 766.74), (778.26, 783.40), (783.40, 787.92),
    (787.92, 791.71), (811.51, 814.86), (821.05, 825.89), (825.89, 832.57),
    (835.22, 839.99), (844.39, 848.91), (853.54, 858.22), (858.22, 862.90),
    (862.90, 866.10), (874.02, 876.65), (887.79, 892.58), (892.58, 897.17),
    (897.17, 902.62), (920.04, 922.53), (927.64, 932.30), (932.30, 936.57),
    (937.77, 942.95), (959.50, 962.04), (977.17, 981.67), (981.67, 987.18),
    (987.18, 993.57), (994.14, 999.80), (999.80, 1008.75), (1010.02, 1014.78),
    (1014.78, 1019.31), (1051.44, 1056.19), (1060.99, 1065.54),
    (1065.54, 1068.60), (1068.90, 1072.75), (1078.24, 1081.79),
]  # fmt: skip

LEAD = 1.0  # silence before the first word
MIC_TAIL = 0.4  # Mic's last word ends this long before the audio does
MIN_PAUSE = 6.0  # System's silence between passages, at least
MAX_PAUSE = 60.0
BETWEEN = 1.5  # Mic's pause between sentences (the endpointer cuts at 0.8 s)
OVERLAP = 5.0  # Mic starts this long before a passage ends
MIC_DBFS = -24.0  # speech level of the synthetic voice

VOICE = "Microsoft David Desktop"
# Common words the meeting does not use, each once per sentence.
ADJECTIVES = """copper velvet crimson frozen hollow golden silver striped dusty
marble emerald crooked purple ancient rusty scarlet narrow gigantic silent
polished""".split()
THINGS = """lantern penguin trumpet volcano pumpkin compass umbrella sailor
blanket walnut kettle pyramid dolphin violin carriage feather candle tractor
cactus glacier parrot anchor barrel helmet lobster snowman crocodile
telescope hammock bicycle""".split()
ACTIONS = """rested beside|vanished behind|glittered near|floated across|
tumbled into|circled around|wandered through""".replace("\n", "").split("|")
PLACES = """garden bakery museum railway library chimney fountain cottage
meadow village tunnel temple stadium harbor forest hospital
castle desert""".split()
# Its last four words are ones both models got right in every healthy run of
# the first fixture. That one ended "beyond the wooden cathedral", and one of
# the four was misheard each time.
LAST = "Final note. The orange balloon drifted across the frozen garden."

ONES = """zero one two three four five six seven eight nine ten eleven twelve
thirteen fourteen fifteen sixteen seventeen eighteen nineteen""".split()
TENS = "- - twenty thirty forty fifty sixty seventy eighty ninety".split()

# Speaks each line of texts.txt in the given folder to <line number>.wav, and
# writes when its words start, a line per text, to starts.txt.
SAY = """
using System; using System.Collections.Generic; using System.Globalization;
using System.IO; using System.Speech.AudioFormat; using System.Speech.Synthesis;
using System.Threading;
public static class Say {
  public static void Run(string dir, string voice) {
    var format = new SpeechAudioFormatInfo(16000, AudioBitsPerSample.Sixteen, AudioChannel.Mono);
    var lines = new List<string>();
    foreach (var text in File.ReadAllLines(Path.Combine(dir, "texts.txt"))) {
      var starts = new SortedDictionary<int, double>();
      using (var tts = new SpeechSynthesizer()) {
        tts.SelectVoice(voice);
        tts.SpeakProgress += (o, e) => {
          lock (starts) starts[e.CharacterPosition] = e.AudioPosition.TotalSeconds;
        };
        tts.SetOutputToWaveFile(Path.Combine(dir, lines.Count + ".wav"), format);
        tts.Speak(text);
        // The events come on other threads, the last after Speak returns.
        for (int i = 0; i < 200; i++) {
          lock (starts) if (starts.Count >= text.Split(' ').Length) break;
          Thread.Sleep(5);
        }
      }
      var row = new List<string>();
      lock (starts) foreach (var s in starts.Values)
        row.Add(s.ToString("F3", CultureInfo.InvariantCulture));
      lines.Add(string.Join(" ", row.ToArray()));
    }
    File.WriteAllLines(Path.Combine(dir, "starts.txt"), lines.ToArray());
  }
}
"""


def number(n: int) -> str:
    if n < 20:
        return ONES[n]
    if n < 100:
        return TENS[n // 10] + (f" {ONES[n % 10]}" if n % 10 else "")
    return f"{ONES[n // 100]} hundred" + (f" {number(n % 100)}" if n % 100 else "")


def sentence(n: int) -> str:
    """Mic's sentence `n` (from 1). The list lengths and strides share no
    factor, so no pair of thing and place comes twice within 540 sentences."""
    k = n - 1
    a = ADJECTIVES[k * 7 % len(ADJECTIVES)]
    b = ADJECTIVES[(k * 7 + 9) % len(ADJECTIVES)]
    thing = THINGS[k * 11 % len(THINGS)]
    act = ACTIONS[k * 3 % len(ACTIONS)]
    place = PLACES[(k * 5 + k // 90) % len(PLACES)]
    return f"Note {number(n)}. The {a} {thing} {act} the {b} {place}."


def sample(name: str) -> Path:
    """An AMI file under data/samples/ami/, where ami_fetch.py puts it, or
    under data/samples/, where it leaves an older copy."""
    found = [p for p in (SAMPLES / "ami" / name, SAMPLES / name) if p.is_file()]
    return (found or [SAMPLES / "ami" / name])[0]


def read_wav(path: Path) -> array.array:
    with wave.open(str(path)) as w:
        if (w.getframerate(), w.getnchannels(), w.getsampwidth()) != (RATE, 1, 2):
            sys.exit(f"{path.name}: expected 16 kHz mono PCM16")
        return array.array("h", w.readframes(w.getnframes()))


def write_wav(path: Path, pcm: array.array) -> None:
    with wave.open(str(path), "wb") as w:
        w.setparams((1, 2, RATE, 0, "NONE", ""))
        w.writeframes(pcm.tobytes())


def rms(pcm: array.array) -> float:
    return math.sqrt(sum(v * v for v in pcm) / max(1, len(pcm)))


def speak(texts: list[str]) -> list[tuple[array.array, list[float]]]:
    """Each text by VOICE, trimmed to its speech and set to MIC_DBFS, with
    the middle of each word."""
    out = []
    with tempfile.TemporaryDirectory() as tmp:
        Path(tmp, "texts.txt").write_text("\n".join(texts) + "\n", encoding="utf-8")
        command = (
            "$ErrorActionPreference = 'Stop'; "
            "Add-Type -ReferencedAssemblies System.Speech -TypeDefinition $env:SAY_CODE; "
            "[Say]::Run($env:SAY_DIR, $env:SAY_VOICE)"
        )
        run = subprocess.run(
            ["powershell", "-NoProfile", "-NonInteractive", "-Command", command],
            env={**os.environ, "SAY_CODE": SAY, "SAY_DIR": tmp, "SAY_VOICE": VOICE},
            capture_output=True,
            text=True,
        )
        if run.returncode:
            sys.exit(f"the Windows voice {VOICE!r} failed:\n{run.stderr.strip()}")
        rows = Path(tmp, "starts.txt").read_text(encoding="utf-8").splitlines()
        for i, (text, row) in enumerate(zip(texts, rows)):
            pcm = read_wav(Path(tmp, f"{i}.wav"))
            loud = [k for k, v in enumerate(pcm) if abs(v) > 300]
            starts = [float(x) for x in row.split()]
            if not loud or len(starts) != len(text.split()):
                sys.exit(f"the Windows voice did not say {text!r} as expected")
            first = max(0, loud[0] - 160)
            pcm = pcm[first : loud[-1] + 160]
            starts = [t - first / RATE for t in starts]
            # A word ends where the next starts, but for the pause after "one."
            ends = [*starts[1:], len(pcm) / RATE]
            middles = [(t + min(e, t + 0.6)) / 2 for t, e in zip(starts, ends)]
            gain = 32768 * 10 ** (MIC_DBFS / 20) / rms(pcm)
            gain = min(gain, 29_000 / max(abs(v) for v in pcm))
            out.append((array.array("h", (round(v * gain) for v in pcm)), middles))
    return out


def passages(words: list[dict], start: float, end: float) -> list[tuple[float, float]]:
    """The meeting from `start` to `end` in passages: cut where nobody speaks
    for 0.3 s once a passage is 20 s long, and at every silence over 2.5 s."""
    out, first, last, before = [], None, 0.0, 0.0
    for w in words:
        if not start <= w["start_time"] < end:
            continue
        gap = w["start_time"] - last
        if first is not None and (gap >= 2.5 or (gap >= 0.3 and last - first >= 20.0)):
            out.append((first - min(0.15, before / 2), last + min(0.3, gap / 2)))
            first = None
        if first is None:
            first, before = w["start_time"], max(0.0, gap)
        last = max(last, w["end_time"])
    if first is not None:
        out.append((first - min(0.15, before / 2), min(last + 0.3, end)))
    return [(a, b) for a, b in out if b - a >= 3.0]


def heard(words: list[dict], a: float, b: float) -> list[dict]:
    """What is said between `a` and `b`: SCORED phrases, then the other words
    by speaker, cut at pauses."""
    out, rest = [], [w for w in words if a <= w["start_time"] < b]
    for t0, t1 in SCORED:
        if a <= t0 and t1 <= b:
            own = [w for w in rest if t0 <= w["start_time"] and w["end_time"] <= t1]
            if len({w["speaker"] for w in own}) != 1:
                sys.exit(f"the reference at {t0} s is not one speaker's: another annotation?")
            out.append((True, own))
            rest = [w for w in rest if w not in own]
    run: list[dict] = []
    for w in sorted(rest, key=lambda w: (w["speaker"], w["start_time"])):
        if run and (w["speaker"] != run[-1]["speaker"] or w["start_time"] - run[-1]["end_time"] > 0.5):
            out.append((False, run))
            run = []
        run.append(w)
    if run:
        out.append((False, run))
    return [
        {
            "speaker": ws[0]["speaker"],
            "scored": scored,
            "t0": ws[0]["start_time"],
            "t1": max(w["end_time"] for w in ws),
            "text": " ".join(w["words"] for w in ws),
            "at": [(w["start_time"] + w["end_time"]) / 2 for w in ws for _ in w["words"].split()],
        }
        for scored, ws in out
    ]


def choose(words: list[dict], seconds: float) -> list[tuple[float, float]]:
    """INTRO, MONOLOGUE, as much of the rest of the meeting as fits, TAIL."""
    rest = [
        p
        for a, b in ((INTRO[1], MONOLOGUE[0]), (MONOLOGUE[1], TAIL[0]), (TAIL[1], 1110.0))
        for p in passages(words, a, b)
    ]
    room = seconds - LEAD - MIC_TAIL - sum(b - a for a, b in (INTRO, MONOLOGUE, TAIL))
    room -= 2 * MIN_PAUSE
    if room < 0:
        sys.exit("--seconds: at least 60")
    picked = [INTRO, MONOLOGUE]
    for a, b in rest:
        if b - a + MIN_PAUSE > room:
            break
        picked.append((a, b))
        room -= b - a + MIN_PAUSE
    if MIN_PAUSE + room / len(picked) > MAX_PAUSE:
        sys.exit("--seconds: the meeting has not that much speech (about an hour at most)")
    return [*picked, TAIL]


def main() -> None:
    ap = argparse.ArgumentParser(description="Build the live test's two-channel fixture.")
    ap.add_argument("--out", type=Path, required=True, help="folder to write to")
    ap.add_argument("--seconds", type=int, default=60)
    ap.add_argument("--ami-wav", type=Path, default=sample(AMI_WAV))
    ap.add_argument("--ami-ref", type=Path, default=sample(AMI_REF))
    args = ap.parse_args()
    for f in (args.ami_wav, args.ami_ref):
        if not f.is_file():
            sys.exit(f"missing {f}: run tools/eval/ami_fetch.py, or pass --ami-wav and --ami-ref")
    seconds = args.seconds
    lines = args.ami_ref.read_text(encoding="utf-8").splitlines()
    words = sorted((json.loads(x) for x in lines), key=lambda w: w["start_time"])
    ami = read_wav(args.ami_wav)

    # System: the passages with equal pauses.
    cuts = choose(words, seconds)
    speech = sum(b - a for a, b in cuts)
    pause = (seconds - LEAD - MIC_TAIL - speech) / (len(cuts) - 1)
    system = array.array("h", bytes(2 * RATE * seconds))
    phrases, spans, at = [], [], LEAD
    for a, b in cuts:
        pcm = ami[round(a * RATE) : round(b * RATE)]
        for i in range(160):  # 10 ms fades: a cut must not click
            pcm[i] = pcm[i] * i // 160
            pcm[-1 - i] = pcm[-1 - i] * i // 160
        i = round(at * RATE)
        system[i : i + len(pcm)] = pcm
        for p in heard(words, a, b):
            t = {k: round(p[k] - a + at, 2) for k in ("t0", "t1")}
            t["at"] = [round(x - a + at, 2) for x in p["at"]]
            phrases.append({"channel": "system", **p, **t})
        spans.append((at, at + b - a))
        at += b - a + pause

    # Mic: over the middle of a long passage, over the end of each and
    # through the pause after it; last, the final sentence.
    said = [sentence(n) for n in range(1, seconds // 5 + 2)]
    voice = speak([*said, LAST])
    final, final_at = voice.pop()
    end = seconds - MIC_TAIL - len(final) / RATE
    windows = []
    for (a, b), (c, _) in zip(spans, spans[1:]):
        if b - a >= 18.0:
            windows.append(((a + b) / 2 - 1.0, b - OVERLAP, 1))
        windows.append((b - OVERLAP, c + 2.0, 99))
    mic = array.array("h", bytes(2 * RATE * seconds))
    placed, free = [], 0.0
    queue = list(zip(said, voice))
    for start, stop, most in windows:
        t = max(start, free)
        while queue and most and t + len(queue[0][1][0]) / RATE <= min(stop, end - 3.0):
            text, (pcm, middles) = queue.pop(0)
            placed.append((t, text, pcm, middles))
            free = t = t + len(pcm) / RATE + BETWEEN
            most -= 1
    placed.append((end, LAST, final, final_at))
    for t, text, pcm, middles in placed:
        i = round(t * RATE)
        mic[i : i + len(pcm)] = pcm
        phrases.append(
            {
                "channel": "mic",
                "speaker": "david",
                "scored": True,
                "t0": round(t, 2),
                "t1": round(t + len(pcm) / RATE, 2),
                "text": text,
                "at": [round(t + x, 2) for x in middles],
            }
        )

    args.out.mkdir(parents=True, exist_ok=True)
    write_wav(args.out / "system.wav", system)
    write_wav(args.out / "mic.wav", mic)
    phrases.sort(key=lambda p: (p["t0"], p["channel"]))
    doc = {
        "schema": 2,
        "seconds": seconds,
        "source": f"system: AMI ES2002a headset mix (CC BY 4.0); mic: {VOICE}",
        "phrases": phrases,
    }
    # One phrase per line.
    text = json.dumps(doc, ensure_ascii=False).replace('{"channel"', '\n{"channel"')
    (args.out / "fixture.json").write_text(text + "\n", encoding="utf-8")
    for ch in ("system", "mic"):
        own = [p for p in phrases if p["channel"] == ch]
        scored = [p for p in own if p["scored"]]
        print(
            f"{ch}: {len(scored)} scored phrases by {len({p['speaker'] for p in scored})} voice(s), "
            f"{sum(len(p['text'].split()) for p in scored)} words, "
            f"{sum(p['t1'] - p['t0'] for p in own):.0f} s of speech in {seconds} s"
        )
    print(f"{len(cuts)} AMI passages, {pause:.1f} s of System silence between them -> {args.out}")


if __name__ == "__main__":
    main()
