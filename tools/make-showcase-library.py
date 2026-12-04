"""Build the demo library the README screenshot is taken from.

    python tools/make-showcase-library.py C:\\Temp\\mio-showcase-lib

This is *not* the inspector fixture: that one exists to exercise edge cases
(one tagged file, one sidecar, a dozen plain ones) and is deliberately ugly. This
one exists to look like a real working library in a screenshot, so it needs
breadth — several categories, loops with a stated tempo, varied sample rates,
cover art on part of it, and tags that the inspector can show when a row is
selected.

The audio is silent: nothing here listens to it, and the indexer reads the header
the same way it reads a real file's. Durations and sample rates are what the
table columns display, so they are varied on purpose.

The real library is never written to by a development pass; this script writes
only under the path it is given.
"""
import struct
import sys
import zlib
from pathlib import Path


# ---------------------------------------------------------------- PNG / WAV


def png(width: int, height: int, top: tuple[int, int, int], bottom: tuple[int, int, int]) -> bytes:
    """A vertical gradient. Cheap to encode, and reads as artwork at 24px."""

    def chunk(kind: bytes, payload: bytes) -> bytes:
        return (
            struct.pack(">I", len(payload))
            + kind
            + payload
            + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
        )

    rows = bytearray()
    for y in range(height):
        t = y / max(1, height - 1)
        rgb = bytes(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3))
        rows += b"\x00" + rgb * width
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        + chunk(b"IEND", b"")
    )


def wav(seconds: float, rate: int = 48000, channels: int = 2) -> bytes:
    """A short audible signal, not silence.

    The waveform dock draws from decoded peaks, so a silent file gives an empty
    rectangle — which is exactly what the first README screenshot had. The signal
    is built as one second of two partials with a percussive envelope, then tiled
    with a slow amplitude swell. Tiling keeps this generator fast: a 30-second
    96 kHz file is 96k samples of work, not 2.9M.
    """
    import math

    frames = int(seconds * rate)
    block = channels * 2
    second = min(frames, rate)
    pattern = []
    for n in range(second):
        t = n / rate
        env = math.exp(-t * 2.2) * 0.55 + 0.12
        sample = env * (
            math.sin(2 * math.pi * 110 * t) * 0.7
            + math.sin(2 * math.pi * 220 * t + 0.4) * 0.3
        )
        pattern.append(max(-1.0, min(1.0, sample)))

    out = bytearray()
    for index in range(frames):
        position = index % second
        # A 1.5 s swell so the repeat does not read as a copy-paste in the peaks.
        swell = 0.65 + 0.35 * math.sin(2 * math.pi * (index / rate) / 1.5)
        value = int(pattern[position] * swell * 20000)
        out += struct.pack("<h", value) * channels
    data = bytes(out)
    fmt = struct.pack("<HHIIHH", 1, channels, rate, rate * block, block, 16)
    body = b"WAVE" + b"fmt " + struct.pack("<I", len(fmt)) + fmt
    body += b"data" + struct.pack("<I", len(data)) + data
    return b"RIFF" + struct.pack("<I", len(body)) + body


def riff_chunk(kind: bytes, payload: bytes) -> bytes:
    chunk = kind + struct.pack("<I", len(payload)) + payload
    if len(payload) & 1:
        chunk += b"\x00"
    return chunk


def bext(description: str, originator: str, date: str) -> bytes:
    body = bytearray(602)
    body[0 : len(description)] = description.encode("ascii")
    body[256 : 256 + len(originator)] = originator.encode("ascii")
    body[320 : 320 + len(date)] = date.encode("ascii")
    body[330:338] = b"10:42:07"
    body += b"A=PCM,F=48000,W=16,T=Mio showcase\r\n"
    return bytes(body)


def ixml(project: str, scene: str, take: str) -> bytes:
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        f"<BWFXML><PROJECT>{project}</PROJECT><SCENE>{scene}</SCENE>"
        "<STEINBERG><ATTR_LIST><ATTR><NAME>TAKE</NAME>"
        f"<VALUE>{take}</VALUE></ATTR></ATTR_LIST></STEINBERG></BWFXML>"
    ).encode("utf-8")


def list_info(artist: str, title: str, comment: str) -> bytes:
    body = b"INFO"
    for code, value in ((b"IART", artist), (b"INAM", title), (b"ICMT", comment)):
        payload = value.encode("ascii")
        body += code + struct.pack("<I", len(payload)) + payload
        if len(payload) & 1:
            body += b"\x00"
    return body


def id3_frame(frame_id: bytes, payload: bytes) -> bytes:
    return frame_id + struct.pack(">I", len(payload)) + b"\x00\x00" + payload


def id3_text(frame_id: bytes, text: str) -> bytes:
    return id3_frame(frame_id, b"\x03" + text.encode("utf-8"))


def id3_apic(image: bytes) -> bytes:
    payload = b"\x03" + b"image/png" + b"\x00" + b"\x03" + b"\x00" + image
    return id3_frame(b"APIC", payload)


def id3_tag(frames: bytes) -> bytes:
    size = len(frames)
    synchsafe = bytes(
        ((size >> 21) & 0x7F, (size >> 14) & 0x7F, (size >> 7) & 0x7F, size & 0x7F)
    )
    return b"ID3\x03\x00\x00" + synchsafe + frames


# ---------------------------------------------------------------- the library


# Palettes for the pack covers, so the cover column is not a row of identical
# squares. Each pack gets one.
COVERS = {
    "Deep House Toolkit": ((24, 42, 84), (96, 196, 232)),
    "Harbour Sessions": ((122, 62, 28), (232, 176, 96)),
    "Impact Pack": ((92, 18, 24), (220, 96, 72)),
    "Field Recordings": ((18, 66, 46), (150, 208, 140)),
    "UI Kit": ((48, 32, 88), (170, 140, 240)),
}


def make_file(
    path: Path,
    seconds: float,
    rate: int,
    channels: int,
    *,
    tags: dict[str, str] | None = None,
    cover: bytes | None = None,
    bwf: tuple[str, str, str] | None = None,
) -> None:
    data = wav(seconds, rate, channels)
    if bwf:
        data += riff_chunk(b"bext", bext(*bwf))
        data += riff_chunk(b"iXML", ixml(bwf[0], bwf[1], bwf[2]))
    if tags:
        frames = b"".join(id3_text(k.encode("ascii"), v) for k, v in tags.items())
        if cover:
            frames += id3_apic(cover)
        data += riff_chunk(b"ID3 ", id3_tag(frames))
    elif cover:
        data += riff_chunk(b"ID3 ", id3_tag(id3_apic(cover)))
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def main() -> None:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "mio-showcase-lib")
    root.mkdir(parents=True, exist_ok=True)

    covers = {name: png(320, 320, *colors) for name, colors in COVERS.items()}

    # --- drums -------------------------------------------------------------
    d = root / "Deep House Toolkit" / "Drums"
    for index, (name, seconds) in enumerate(
        [("Kick_Deep_01", 0.62), ("Kick_Punch_02", 0.48), ("Kick_808_Sub", 1.10)]
    ):
        make_file(
            d / f"{name}.wav",
            1.2,
            48000,
            2,
            tags={"TIT2": name.replace("_", " "), "TPE1": "Naimio", "TCON": "Drums"},
            cover=covers["Deep House Toolkit"],
            bwf=("Deep House Toolkit", "Drums", str(index + 1)),
        )
    for name, seconds in [("Snare_Crack", 0.42), ("Clap_Wide", 0.55), ("Snare_Rimshot", 0.30)]:
        make_file(d / f"{name}.wav", 1.0, 48000, 2, cover=covers["Deep House Toolkit"])
    for name in ["Hihat_Closed_01", "Hihat_Open_02", "Ride_Bell", "Crash_Soft"]:
        make_file(d / f"{name}.wav", 1.5, 48000, 2, cover=covers["Deep House Toolkit"])
    for name, bpm in [("Drumloop_124BPM", 124), ("Top_Loop_124BPM", 124), ("Shaker_Loop_124BPM", 124)]:
        make_file(d / f"{name}.wav", 3.87, 48000, 2, cover=covers["Deep House Toolkit"])

    # --- bass, synths, keys -------------------------------------------------
    m = root / "Deep House Toolkit" / "Music"
    for name, seconds in [
        ("Bass_One_Shot_C", 0.90),
        ("Bass_Sub_Long", 2.40),
        ("Reese_Growl_124BPM", 3.87),
        ("Synth_Lead_Pluck", 1.20),
        ("Pad_Warm_Am", 6.00),
        ("Piano_Chord_Gm", 2.80),
        ("Rhodes_Stab", 1.40),
        ("Bell_Mallet_C", 2.20),
    ]:
        make_file(
            m / f"{name}.wav",
            seconds,
            48000,
            2,
            tags={"TIT2": name.replace("_", " "), "TPE1": "Naimio", "TALB": "Deep House Toolkit"},
            cover=covers["Deep House Toolkit"],
        )

    # --- field recordings, with a real BWF/iXML payload ---------------------
    f = root / "Harbour Sessions" / "Foley"
    for name, seconds, bwf in [
        ("Door_Slam_Take3", 1.80, ("Harbour Sessions", "Pier 7", "3")),
        ("Door_Creak_Slow", 3.40, ("Harbour Sessions", "Pier 7", "5")),
        ("Footsteps_Gravel", 4.20, ("Harbour Sessions", "Lane", "2")),
        ("Keys_Jingle", 1.10, ("Harbour Sessions", "Gate", "1")),
        ("Paper_Unwrap", 2.60, ("Harbour Sessions", "Crate", "4")),
        ("Water_Drip_Tank", 5.50, ("Harbour Sessions", "Tank", "7")),
    ]:
        make_file(
            f / f"{name}.wav",
            seconds,
            96000,
            2,
            tags={
                "TIT2": name.replace("_", " "),
                "TPE1": "Naimio Field Unit",
                "TALB": "Harbour Sessions",
                "COMM": "Recorded on the pier, windy day.",
            },
            cover=covers["Harbour Sessions"],
            bwf=bwf,
        )

    # --- impacts, weapons, nature ------------------------------------------
    i = root / "Impact Pack" / "Impacts"
    for name, seconds in [
        ("Metal_Impact_Heavy", 2.10),
        ("Metal_Clang_Short", 0.80),
        ("Glass_Break_Large", 2.60),
        ("Wood_Crack", 0.55),
        ("Concrete_Debris", 3.20),
    ]:
        make_file(i / f"{name}.wav", seconds, 48000, 2, cover=covers["Impact Pack"])

    w = root / "Impact Pack" / "Weapons"
    for name, seconds in [
        ("Gunshot_Rifle_Distant", 2.40),
        ("Gunshot_Pistol_Close", 1.60),
        ("Blade_Swing_Fast", 0.70),
        ("Casing_Drop_Concrete", 1.20),
    ]:
        make_file(w / f"{name}.wav", seconds, 48000, 2, cover=covers["Impact Pack"])

    n = root / "Field Recordings" / "Nature"
    for name, seconds in [
        ("Rain_Heavy_Loop", 12.0),
        ("Thunder_Distant", 8.5),
        ("Wind_Forest", 20.0),
        ("Birds_Spring_Morning", 15.0),
        ("Stream_Small", 18.0),
    ]:
        make_file(n / f"{name}.wav", seconds, 96000, 2, cover=covers["Field Recordings"])

    a = root / "Field Recordings" / "Ambience"
    for name, seconds in [
        ("City_Street_Evening", 30.0),
        ("Room_Tone_Studio_A", 25.0),
        ("Market_Crowd_Walla", 22.0),
    ]:
        make_file(a / f"{name}.wav", seconds, 96000, 2, cover=covers["Field Recordings"])

    # --- UI kit ------------------------------------------------------------
    u = root / "UI Kit" / "UI"
    for name, seconds in [
        ("Click_Button_Soft", 0.18),
        ("Notification_Alert", 0.90),
        ("Error_Warning_Buzz", 0.60),
        ("Typing_Keyboard_Fast", 2.40),
        ("Reward_Chime", 1.60),
    ]:
        make_file(u / f"{name}.wav", seconds, 44100, 2, cover=covers["UI Kit"])

    # One pack keeps its picture as a sidecar rather than in every file, which is
    # what most real libraries look like.
    s = root / "Field Recordings" / "Sidecar Pack"
    make_file(s / "Room_Tone_Empty_Hall.wav", 9.0, 48000, 2)
    make_file(s / "Door_Handle_Rattle.wav", 1.30, 48000, 2)
    (s / "cover.png").write_bytes(png(256, 256, (30, 60, 70), (120, 180, 170)))

    count = len(list(root.rglob("*.wav")))
    print(f"showcase library written to {root} ({count} wav files)")


if __name__ == "__main__":
    main()
