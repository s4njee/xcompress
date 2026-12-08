#!/usr/bin/env python3
"""Record xc's terminal demo as an MP4 and a GIF.

Each command runs for real in a pseudo-terminal of the demo's size. Its
output, with the time each byte arrived, goes through a small terminal
emulator, and the screen is drawn with PIL in a window like a terminal's.
Typing and pauses are added between commands; nothing else is edited.

    python3 -I scripts/record-demo.py --xc target/release/xc \\
        --work /mnt/scratch/xc-demo --out docs/assets/xc-demo

needs Python 3 with Pillow, ffmpeg, and the fonts named in FONTS.
"""

import argparse
import codecs
import fcntl
import os
import pty
import random
import select
import shutil
import struct
import subprocess
import termios
import time
import unicodedata
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

COLS, ROWS = 100, 24
FPS = 25
TITLE = "xc — one archiver for tar, ZIP, 7z and RAR"

# The xs record's dark paper and inks, with xc's crimson.
PAPER = (11, 13, 11)
CHROME = (18, 18, 18)
RULE = (40, 40, 40)
TEXT = (230, 230, 230)
MUTED = (157, 157, 157)
CRIMSON = (220, 20, 60)
GREEN = (81, 189, 96)

FONTS = [
    "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
]
BOLD_FONTS = [
    "/usr/share/fonts/Adwaita/AdwaitaMono-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono-Bold.ttf",
]
FONT_SIZE = 17
LINE = 1.32

ANSI16 = [
    (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16),
    (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229),
    (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67),
    (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
]


def xterm256(n):
    if n < 16:
        return ANSI16[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return (steps[n // 36], steps[n // 6 % 6], steps[n % 6])
    v = 8 + (n - 232) * 10
    return (v, v, v)


def width_of(ch):
    if unicodedata.combining(ch):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in "WF" else 1


class Screen:
    """Enough of a VT100 for line-oriented programs: cursor moves, erases,
    colours, and scrolling."""

    def __init__(self, cols, rows):
        self.cols, self.rows = cols, rows
        self.cells = [[(" ", None, False)] * cols for _ in range(rows)]
        self.x = self.y = 0
        self.fg, self.bold = None, False
        self.cursor = True
        self.pending = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

    def snapshot(self):
        return (tuple(tuple(row) for row in self.cells), self.x, self.y, self.cursor)

    def scroll(self):
        self.cells.pop(0)
        self.cells.append([(" ", None, False)] * self.cols)

    def newline(self):
        if self.y == self.rows - 1:
            self.scroll()
        else:
            self.y += 1

    def put(self, ch):
        w = width_of(ch)
        if w == 0:
            return
        if self.x + w > self.cols:
            self.x = 0
            self.newline()
        self.cells[self.y][self.x] = (ch, self.fg, self.bold)
        if w == 2 and self.x + 1 < self.cols:
            self.cells[self.y][self.x + 1] = ("", self.fg, self.bold)
        self.x += w

    def erase_line(self, mode):
        row = self.cells[self.y]
        span = {0: range(self.x, self.cols), 1: range(0, self.x + 1), 2: range(self.cols)}[mode]
        for i in span:
            if i < self.cols:
                row[i] = (" ", None, False)

    def csi(self, params, final):
        private = params.startswith("?")
        nums = [int(p) if p.isdigit() else 0 for p in params.lstrip("?").split(";")] if params.lstrip("?") else []
        n = nums[0] if nums and nums[0] else 1
        if private:
            if final in "hl" and 25 in nums:
                self.cursor = final == "h"
            return
        if final == "A":
            self.y = max(0, self.y - n)
        elif final == "B":
            self.y = min(self.rows - 1, self.y + n)
        elif final == "C":
            self.x = min(self.cols - 1, self.x + n)
        elif final == "D":
            self.x = max(0, self.x - n)
        elif final == "G":
            self.x = min(self.cols - 1, n - 1)
        elif final in "Hf":
            row = nums[0] if nums else 1
            col = nums[1] if len(nums) > 1 else 1
            self.y, self.x = max(0, min(self.rows - 1, row - 1)), max(0, min(self.cols - 1, col - 1))
        elif final == "J":
            mode = nums[0] if nums else 0
            if mode in (2, 3):
                self.cells = [[(" ", None, False)] * self.cols for _ in range(self.rows)]
            elif mode == 0:
                self.erase_line(0)
                for r in range(self.y + 1, self.rows):
                    self.cells[r] = [(" ", None, False)] * self.cols
        elif final == "K":
            self.erase_line(nums[0] if nums else 0)
        elif final == "m":
            self.sgr(nums or [0])

    def sgr(self, nums):
        i = 0
        while i < len(nums):
            p = nums[i]
            if p == 0:
                self.fg, self.bold = None, False
            elif p == 1:
                self.bold = True
            elif p == 22:
                self.bold = False
            elif p == 39:
                self.fg = None
            elif 30 <= p <= 37:
                self.fg = ANSI16[p - 30]
            elif 90 <= p <= 97:
                self.fg = ANSI16[p - 90 + 8]
            elif p == 38 and i + 2 < len(nums) and nums[i + 1] == 5:
                self.fg = xterm256(nums[i + 2])
                i += 2
            elif p == 38 and i + 4 < len(nums) and nums[i + 1] == 2:
                self.fg = tuple(nums[i + 2:i + 5])
                i += 4
            i += 1

    def feed(self, data: bytes):
        text = self.decoder.decode(data)
        text = self.pending + text
        self.pending = ""
        i = 0
        while i < len(text):
            ch = text[i]
            if ch == "\x1b":
                if i + 1 >= len(text):
                    self.pending = text[i:]
                    return
                if text[i + 1] == "[":
                    j = i + 2
                    while j < len(text) and not ("@" <= text[j] <= "~"):
                        j += 1
                    if j >= len(text):
                        self.pending = text[i:]
                        return
                    self.csi(text[i + 2:j], text[j])
                    i = j + 1
                    continue
                i += 2
                continue
            if ch == "\r":
                self.x = 0
            elif ch == "\n":
                self.newline()
            elif ch == "\b":
                self.x = max(0, self.x - 1)
            elif ch == "\t":
                self.x = min(self.cols - 1, (self.x // 8 + 1) * 8)
            elif ch >= " ":
                self.put(ch)
            i += 1


class Fonts:
    def __init__(self):
        self.regular = [ImageFont.truetype(f, FONT_SIZE) for f in FONTS if os.path.exists(f)]
        self.bold = [ImageFont.truetype(f, FONT_SIZE) for f in BOLD_FONTS if os.path.exists(f)]
        self.cache = {}
        probe = self.regular[0]
        self.cell_w = round(probe.getlength("M"))
        self.cell_h = round(FONT_SIZE * LINE)
        self.ascent = probe.getmetrics()[0]

    @staticmethod
    def bits(font, ch):
        image = Image.new("L", (FONT_SIZE * 3, FONT_SIZE * 2))
        ImageDraw.Draw(image).text((2, 2), ch, font=font, fill=255)
        return image.tobytes()

    def pick(self, ch, bold):
        key = (ch, bold)
        if key not in self.cache:
            fonts = (self.bold or self.regular) if bold else self.regular
            chosen = fonts[-1]
            for font in fonts:
                if self.bits(font, ch) != self.bits(font, "\U0010ffff"):
                    chosen = font
                    break
            self.cache[key] = chosen
        return self.cache[key]


def render(snapshot, fonts, title):
    cells, cx, cy, cursor = snapshot
    pad, bar = 22, 38
    w = COLS * fonts.cell_w + 2 * pad
    h = ROWS * fonts.cell_h + 2 * pad + bar
    image = Image.new("RGB", (w + 40, h + 40), (28, 28, 30))
    draw = ImageDraw.Draw(image)
    ox, oy = 20, 20
    draw.rounded_rectangle((ox, oy, ox + w, oy + h), radius=10, fill=PAPER, outline=RULE)
    draw.rounded_rectangle((ox, oy, ox + w, oy + bar), radius=10, fill=CHROME)
    draw.rectangle((ox, oy + bar - 10, ox + w, oy + bar), fill=CHROME)
    draw.line((ox, oy + bar, ox + w, oy + bar), fill=RULE)
    for i, colour in enumerate([(255, 95, 86), (255, 189, 46), (39, 201, 63)]):
        x = ox + 20 + i * 20
        draw.ellipse((x - 6, oy + bar / 2 - 6, x + 6, oy + bar / 2 + 6), fill=colour)
    title_font = fonts.regular[0]
    tw = title_font.getlength(title)
    draw.text((ox + (w - tw) / 2, oy + bar / 2), title, font=title_font, fill=MUTED, anchor="lm")
    top = oy + bar + pad
    for r, row in enumerate(cells):
        y = top + r * fonts.cell_h
        for c, (ch, fg, bold) in enumerate(row):
            if ch in ("", " "):
                continue
            x = ox + pad + c * fonts.cell_w
            font = fonts.pick(ch, bold)
            draw.text((x, y + fonts.cell_h / 2), ch, font=font, fill=fg or TEXT, anchor="lm")
    if cursor:
        x = ox + pad + cx * fonts.cell_w
        y = top + cy * fonts.cell_h
        draw.rectangle((x, y + 2, x + fonts.cell_w - 1, y + fonts.cell_h - 2), fill=(200, 200, 200))
    return image


class Recorder:
    def __init__(self, work, env):
        self.screen = Screen(COLS, ROWS)
        self.clock = 0.0
        self.frames = []  # (time, snapshot)
        self.work = work
        self.env = env

    def mark(self):
        snap = self.screen.snapshot()
        if not self.frames or self.frames[-1][1] != snap:
            self.frames.append((self.clock, snap))

    def wait(self, seconds):
        self.clock += seconds
        self.mark()

    def prompt(self):
        self.screen.feed(b"\x1b[38;2;81;189;96mdemo\x1b[0m \x1b[38;2;220;20;60m\xe2\x9d\xaf\x1b[0m ")
        self.mark()

    def type(self, text, rng):
        for ch in text:
            self.screen.feed(ch.encode())
            self.clock += rng.uniform(0.035, 0.085)
            self.mark()

    def comment(self, text, rng, pause=0.9):
        self.prompt()
        self.wait(0.5)
        self.screen.feed(b"\x1b[38;2;124;124;124m")
        self.type("# " + text, rng)
        self.screen.feed(b"\x1b[0m\r\n")
        self.wait(pause)

    def run(self, command, rng, pause=1.6):
        self.prompt()
        self.wait(0.5)
        self.type(command, rng)
        self.wait(0.35)
        self.screen.feed(b"\r\n")
        self.screen.cursor = False
        self.mark()
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        process = subprocess.Popen(
            ["bash", "-c", command], cwd=self.work, env=self.env,
            stdin=slave, stdout=slave, stderr=slave, start_new_session=True, close_fds=True,
        )
        os.close(slave)
        start = time.monotonic()
        base = self.clock
        while True:
            ready, _, _ = select.select([master], [], [], 0.05)
            if ready:
                try:
                    data = os.read(master, 65536)
                except OSError:
                    data = b""
                if not data:
                    break
                self.clock = base + (time.monotonic() - start)
                self.screen.feed(data)
                self.mark()
            elif process.poll() is not None:
                # Drain what is left, then stop.
                continue
        process.wait()
        os.close(master)
        self.clock = base + (time.monotonic() - start)
        self.screen.cursor = True
        self.mark()
        self.wait(pause)


def make_tree(root):
    """A small source tree and a large, realistic server log."""
    if (root / "project").exists():
        return
    project = root / "project"
    (project / "src").mkdir(parents=True)
    (project / "data").mkdir()
    repo = Path(__file__).resolve().parent.parent
    for path in sorted((repo / "crates/xc-core/src").rglob("*.rs"))[:60]:
        target = project / "src" / path.relative_to(repo / "crates/xc-core/src")
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, target)
    shutil.copyfile(repo / "README.md", project / "README.md")
    rng = random.Random(7)
    paths = ["/api/v1/archives", "/api/v1/archives/{}/members", "/healthz", "/api/v1/jobs/{}",
             "/static/app.{}.js", "/api/v1/search?q={}"]
    agents = ["curl/8.9.1", "Mozilla/5.0 (X11; Linux x86_64)", "xc-gui/0.3", "Go-http-client/2.0"]
    with open(project / "data/server.log", "w") as out:
        t = 1_765_000_000
        lines = []
        while out.tell() < 240 * 1024 * 1024:
            for _ in range(5000):
                t += rng.randint(0, 3)
                path = rng.choice(paths).format(rng.randint(1, 99999))
                lines.append(
                    f"{t} 10.0.{rng.randint(0, 255)}.{rng.randint(1, 254)} "
                    f"{rng.choice(['GET', 'GET', 'GET', 'POST', 'PUT'])} {path} "
                    f"{rng.choice([200, 200, 200, 201, 304, 404, 500])} {rng.randint(120, 98000)}B "
                    f"{rng.randint(1, 900)}ms \"{rng.choice(agents)}\" req={rng.getrandbits(64):016x}\n"
                )
            out.write("".join(lines))
            lines.clear()


def encode(frames, fonts, out, end_hold=2.5):
    tmp = out.parent / (out.name + ".frames")
    shutil.rmtree(tmp, ignore_errors=True)
    tmp.mkdir(parents=True)
    # Sample the timeline at FPS, keeping each distinct screen once with its duration.
    end = frames[-1][0] + end_hold
    timeline = []
    i = 0
    t = 0.0
    while t <= end:
        while i + 1 < len(frames) and frames[i + 1][0] <= t:
            i += 1
        if not timeline or timeline[-1][0] != i:
            timeline.append([i, 1])
        else:
            timeline[-1][1] += 1
        t += 1 / FPS
    concat = []
    for n, (index, count) in enumerate(timeline):
        path = tmp / f"{n:05d}.png"
        render(frames[index][1], fonts, TITLE).save(path)
        concat.append(f"file '{path.name}'\nduration {count / FPS:.4f}\n")
    concat.append(f"file '{len(timeline) - 1:05d}.png'\n")
    (tmp / "list.txt").write_text("".join(concat))
    mp4 = out.with_suffix(".mp4")
    gif = out.with_suffix(".gif")
    common = ["ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", str(tmp / "list.txt")]
    subprocess.run(common + ["-vf", f"fps={FPS},format=yuv420p", "-c:v", "libx264", "-crf", "18",
                             "-preset", "slow", "-movflags", "+faststart", str(mp4)], check=True)
    subprocess.run(common + ["-vf", f"fps=12,split[a][b];[a]palettegen=max_colors=96[p];[b][p]paletteuse=dither=none",
                             str(gif)], check=True)
    shutil.rmtree(tmp)
    return mp4, gif


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--xc", required=True, type=Path)
    parser.add_argument("--work", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path, help="path without extension")
    parser.add_argument("--still", type=float, nargs="*", default=[],
                        help="also save PNG stills at these seconds")
    args = parser.parse_args()
    xc_dir = args.xc.resolve().parent
    args.work.mkdir(parents=True, exist_ok=True)
    make_tree(args.work)
    for leftover in ["backup.tar.gz", "backup.tar.zst", "restored"]:
        path = args.work / leftover
        if path.is_dir():
            shutil.rmtree(path)
        elif path.exists():
            path.unlink()
    env = {
        "PATH": f"{xc_dir}:/usr/bin:/bin",
        "HOME": str(args.work),
        "XDG_CACHE_HOME": str(args.work / ".cache"),
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "LANG": "en_US.UTF-8",
        "LC_ALL": "en_US.UTF-8",
    }
    rng = random.Random(3)
    rec = Recorder(args.work, env)
    rec.wait(0.6)
    rec.comment("a source tree and a 240 MiB server log", rng)
    rec.run("xc create backup.tar.gz project/", rng, pause=2.2)
    rec.run("xc create backup.tar.zst project/", rng, pause=1.8)
    rec.run("xc info backup.tar.zst", rng, pause=2.4)
    rec.comment("read one file without decoding the rest", rng, pause=0.6)
    rec.run("xc cat backup.tar.zst project/src/cancel.rs | head -8", rng, pause=2.0)
    rec.run("xc extract backup.tar.zst -C restored && diff -r project restored/project && echo identical",
            rng, pause=1.8)
    rec.run("xc create backup.tar.zst project/", rng, pause=3.0)
    fonts = Fonts()
    args.out.parent.mkdir(parents=True, exist_ok=True)
    for second in args.still:
        index = max(i for i, (t, _) in enumerate(rec.frames) if t <= second)
        render(rec.frames[index][1], fonts, TITLE).save(f"{args.out}-{second:g}s.png")
    mp4, gif = encode(rec.frames, fonts, args.out)
    print(f"{mp4} {gif} {rec.clock:.1f}s")


if __name__ == "__main__":
    main()
