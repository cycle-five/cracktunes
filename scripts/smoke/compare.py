"""Compares a smoke-test run with the expected one: compare.py <expected> <run>.
Says what the bot said, asked for or played differently. Exits 1 if anything."""
import collections
import json
import re
import sys
from pathlib import Path

import numpy as np

RATE = 48000
expected, run = Path(sys.argv[1]), Path(sys.argv[2])
flags = []


def steps(folder):
    """What was said after each command, without the IDs and times that always
    differ. The order within a step is not compared: two replies can race."""
    found = []
    for line in (folder / "log.jsonl").read_text().splitlines():
        entry = json.loads(line)
        if entry["kind"] == "heard":
            continue
        text = re.sub(r"\d{17,20}", "ID", entry["text"])
        text = re.sub(r"\(\d+ms\)", "(N ms)", text)
        text = re.sub(r"<t:\d+", "<t:TIME", text)
        # Depends on the second the command came in: compared to ten seconds.
        text = re.sub(
            r"(until play: |Paused at )(\d+):(\d\d)",
            lambda m: f"{m[1]}about {round((int(m[2]) * 60 + int(m[3])) / 10) * 10} s",
            text,
        )
        text = f"{entry.get('where', '')} {entry['kind']}: {text}"
        if entry["kind"] in ("command", "moves"):
            found.append((text, []))
        elif found:
            found[-1][1].append(text)
    return found


def compare_replies():
    a, b = steps(expected), steps(run)
    if [name for name, _ in a] != [name for name, _ in b]:
        flags.append("the two runs did not run the same commands; record again")
        return
    for (name, said), (_, now) in zip(a, b):
        was, now = collections.Counter(said), collections.Counter(now)
        for text in (was - now).elements():
            flags.append(f"after `{name}`: no longer\n      {text}")
        for text in (now - was).elements():
            flags.append(f"after `{name}`: new\n      {text}")


def traffic(folder):
    """Which kinds of request were made. Signed paths and the numbered servers
    differ between visits, and how many parts a file comes in may too."""
    kinds = set()
    for line in (folder / "traffic.txt").read_text().splitlines():
        method, host, path, what = line.split(" ", 3)
        host = re.sub(r"^[^.]+\.googlevideo\.com$", "*.googlevideo.com", host)
        path = re.sub(r"[^/]*(\d|[A-Za-z0-9_-]{20})[^/]*", "*", path)
        kinds.add(f"{method} {host}{re.sub(r'(/[*])+', '/*', path)[:90]} {what}")
    return kinds


def compare_traffic():
    a, b = traffic(expected), traffic(run)
    flags.extend(f"no longer asks for {kind}" for kind in sorted(a - b))
    flags.extend(f"now asks for {kind}" for kind in sorted(b - a))


def heard(folder):
    """The sound while each thing played, from the first sound on."""
    start = int((folder / "heard.start").read_text())
    pcm = np.fromfile(folder / "heard.s16", "<i2").reshape(-1, 2).mean(1) / 32768
    parts = {}
    for line in (folder / "log.jsonl").read_text().splitlines():
        entry = json.loads(line)
        if entry["kind"] == "heard":
            a, b = ((entry[k] - start) * RATE // 1000 for k in ("from", "at"))
            parts[entry["text"]] = pcm[max(a, 0) : b]
    return parts


def loudness(x, size=RATE // 50):
    x = x[: len(x) // size * size].reshape(-1, size)
    return np.sqrt((x**2).mean(1))


def best_match(x, piece):
    """Where `piece` lies in `x`, and how alike they are there, from 0 to 1."""
    size = 1 << int(np.ceil(np.log2(len(x) + len(piece))))
    hits = np.fft.irfft(np.fft.rfft(x, size) * np.conj(np.fft.rfft(piece, size)), size)
    hits = hits[: len(x) - len(piece) + 1]
    energy = np.concatenate([[0], np.cumsum(x**2)])
    energy = energy[len(piece) :] - energy[: -len(piece)]
    alike = hits / np.sqrt(np.maximum(energy, 1e-9) * max((piece**2).sum(), 1e-9))
    return int(alike.argmax()), float(alike.max())


def compare_sound():
    a, b = heard(expected), heard(run)
    for name, was in a.items():
        now = b.get(name, np.zeros(0))
        loud_was, loud_now = (np.flatnonzero(loudness(x) > 1e-4) for x in (was, now))
        seconds = len(loud_was) / 50, len(loud_now) / 50
        if min(seconds) < 1:
            same = abs(seconds[0] - seconds[1]) < 1
            print(f"  {'ok  ' if same else 'DIFF'} {name}: {seconds[0]:.1f} s of sound, now {seconds[1]:.1f} s")
            if not same:
                flags.append(f"{name}: {seconds[0]:.1f} s of sound before, {seconds[1]:.1f} s now")
            continue
        # One-second pieces of the new sound, each looked for in the old.
        scores, shifts, levels = [], [], []
        for at in range(0, len(now) - RATE, RATE // 2):
            piece = now[at : at + RATE]
            if (loudness(piece) > 1e-4).mean() < 0.9 or len(was) < RATE:
                continue
            place, alike = best_match(was, piece)
            scores.append(alike)
            shifts.append((place - at) / RATE)
            levels.append(np.sqrt((piece**2).sum() / max((was[place : place + RATE] ** 2).sum(), 1e-9)))
        # A piece from past the old recording's end is not in it: with a shift of
        # s seconds, that many seconds of pieces may find nothing.
        shift = float(np.median(shifts)) if shifts else 0.0
        allowed = int(np.ceil(abs(shift) * 2)) + 1
        kept = sorted(scores)[allowed:] or [0.0]
        level = float(np.median(levels)) if levels else 0.0
        problems = []
        if kept[0] < 0.9:
            problems.append(f"does not sound the same (worst second {kept[0]:.2f}, typical {np.median(scores) if scores else 0:.2f})")
        if abs(shift) > 2:
            problems.append(f"plays from {abs(shift):.1f} s {'later' if shift > 0 else 'earlier'} in the song")
        if abs(level - 1) > 0.1:
            problems.append(f"is {level:.2f} times as loud")
        if abs(seconds[0] - seconds[1]) > 2.5:
            problems.append(f"lasts {seconds[1]:.1f} s, was {seconds[0]:.1f} s")
        print(f"  {'DIFF' if problems else 'ok  '} {name}: {seconds[1]:.1f} s heard, alike {kept[0]:.2f}, level {level:.2f}, shift {shift:+.2f} s")
        flags.extend(f"{name}: {problem}" for problem in problems)


print(f"{run.name} compared with the recording of {(expected / 'name').read_text().strip()}")
compare_replies()
compare_traffic()
compare_sound()
print("\nSAME" if not flags else f"\n{len(flags)} DIFFERENT:")
for flag in flags:
    print(f"  - {flag}")
sys.exit(bool(flags))
