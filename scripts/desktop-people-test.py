#!/usr/bin/env python3
"""Linux 桌面验收：联系人很多时，滚到列表底部点人名，列表不跳动。

点联系人会重建整个邮件界面，联系人列表也重新创建。滚动位置以前在列表显示之后才恢复，
网页先画出列表顶端，几帧之后才回到原处，看起来整列跳了一下。这里以每秒 60 帧录屏，
逐帧检查：点击之后没有任何一帧显示的是列表顶端。

需要 Xvfb、xdotool、FFmpeg 和 AT-SPI：
  xvfb-run -a -s "-screen 0 1280x820x24" /usr/bin/python3 scripts/desktop-people-test.py
"""
import contextlib
import os
import pathlib
import subprocess
import sys
import tempfile
import time

BIN = pathlib.Path(os.environ.get("BIN", "target/debug")).resolve()
PEOPLE = 80
# 依次点击的行：从列表底部往上数第几行可见的联系人。
PICKS = (1, 4, 2, 6, 3)
BUTTON = "button|push button"


def wait_for(description, check, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.25)
    raise RuntimeError(f"等待超时：{description}")


def command(*args):
    return subprocess.check_output([str(a) for a in args], text=True, stderr=subprocess.DEVNULL).strip()


@contextlib.contextmanager
def process(args, log):
    with log.open("w") as output:
        proc = subprocess.Popen([str(a) for a in args], stdout=output, stderr=output)
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def write_mailbox(directory):
    """80 位联系人各来一封信。"""
    directory.mkdir()
    for n in range(PEOPLE):
        (directory / f"p{n}.eml").write_text(
            f"From: Person {n:02d} <p{n}@example.com>\nTo: Lin Chen <lin@example.com>\n"
            f"Date: Mon, {1 + n % 28:02d} Jun 2026 {n % 24:02d}:00:00 +0000\n"
            f"Message-ID: <p{n}@example.com>\nSubject: Hello {n}\n"
            f"Content-Type: text/plain; charset=utf-8\n\nHello from person {n}.\n")


def profiles(region, seconds, action):
    """录下屏幕上 region（x, y, 宽, 高）这一块，返回每一帧的行亮度轮廓：每行一个 0–255 的平均灰度。

    整列跳动时各行的轮廓整体错位；只有选中行高亮变化时，轮廓只在那一两行有差别。"""
    x, y, w, h = region
    with tempfile.TemporaryDirectory() as tmp:
        video = pathlib.Path(tmp) / "clip.mkv"
        recorder = subprocess.Popen(
            ["ffmpeg", "-loglevel", "error", "-y", "-f", "x11grab", "-framerate", "60",
             "-video_size", f"{x + w}x{y + h}", "-i", os.environ["DISPLAY"], "-t", str(seconds),
             "-c:v", "ffv1", str(video)])
        time.sleep(0.4)
        action()
        recorder.wait()
        raw = subprocess.check_output(
            ["ffmpeg", "-loglevel", "error", "-i", str(video),
             "-vf", f"crop={w}:{h}:{x}:{y},scale=1:{h}:flags=area,format=gray",
             "-f", "rawvideo", "-"])
    return [raw[i:i + h] for i in range(0, len(raw) - h + 1, h)]


def distance(a, b):
    return sum(abs(p - q) for p, q in zip(a, b)) / len(a)


def run(root):
    os.environ.update(PARLEY_CONFIG_DIR=str(root / "config"), PARLEY_SYNC_INTERVAL_SECONDS="0")

    # Native（AccessKit）只在辅助技术总线标为启用时提供无障碍树。
    subprocess.run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                    "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "IsEnabled", "<true>"],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    def nodes():
        pending = [Atspi.get_desktop(0)]
        while pending:
            node = pending.pop()
            if node is None:
                continue
            try:
                role, name = node.get_role_name(), node.get_name().strip()
                children = [node.get_child_at_index(i) for i in reversed(range(node.get_child_count()))]
            except GLib.Error:
                continue
            yield node, role, name
            pending.extend(children)

    def rect(node):
        extents = node.get_extents(Atspi.CoordType.SCREEN)
        return extents.x, extents.y, extents.width, extents.height

    def rows():
        """联系人列表的行：(名字, 位置)，按从上到下排列。"""
        prefix = "Open conversation with "
        found = [(label[len(prefix):], rect(node)) for node, role, label in nodes()
                 if role in BUTTON.split("|") and label.startswith(prefix)]
        return sorted(found, key=lambda item: item[1][1])

    def visible_rows(top, bottom):
        return [(name, r) for name, r in rows() if r[1] >= top and r[1] + r[3] <= bottom]

    def current():
        return [label for node, role, label in nodes() if role == "heading" and label.startswith("Person ")]

    def scenario():
        wait_for("联系人列表", lambda: len(rows()) == PEOPLE)
        first = rows()[0][1]
        # 列表可见区域：第一行的左右，从第一行顶端到最后一行可见的底部（窗口 820 高，下面还有一行文件夹图标，约 44px）。
        top = first[1]
        x, width = first[0], first[2]
        shown = [r for _, r in rows() if r[1] + r[3] <= 700]
        bottom = max(r[1] + r[3] for r in shown)
        region = (x, top, width, bottom - top)
        at_top = profiles(region, 0.3, lambda: None)[-1]

        command("xdotool", "mousemove", x + width // 2, (top + bottom) // 2)
        for _ in range(10):
            command("xdotool", "click", "--repeat", 20, "--delay", 10, 5)
            time.sleep(0.2)
        time.sleep(1)
        last = rows()[-1][1]
        assert last[1] + last[3] <= 780, f"联系人列表没有滚到底：{rows()[-1]}"
        print("通过：联系人列表滚到了底部")

        for n, pick in enumerate(PICKS):
            candidates = visible_rows(top, bottom)
            name, (rx, ry, rw, rh) = candidates[-pick]
            frames = profiles(region, 1.5, lambda: command(
                "xdotool", "mousemove", rx + rw // 2, ry + rh // 2, "click", 1))
            wait_for(f"打开与 {name} 的对话", lambda: name in current())
            final = frames[-1]
            # 选中行变化之外，每一帧都应更接近点击后的样子，而不是列表顶端。
            jumped = [i for i, f in enumerate(frames) if distance(f, at_top) < distance(f, final)]
            assert not jumped, f"点 {name} 后列表跳到了顶端（第 {jumped[0]} 帧起，共 {len(jumped)} 帧）"
            after = dict(visible_rows(top, bottom)).get(name)
            assert after and abs(after[1] - ry) <= 2, f"点 {name} 后这一行的位置变了：{ry} → {after}"
            print(f"通过：第 {n + 1} 次点击（{name}），列表没有跳动")

    with process([BIN / "parley-desktop", "--mailbox", root / "mail", "--me", "lin@example.com"],
                 root / "desktop.log"):
        command("timeout", "60", "xdotool", "search", "--sync", "--name", "^Parley$")
        try:
            scenario()
        except Exception:
            artifact = os.getenv("ARTIFACT_DIR")
            if artifact:
                pathlib.Path(artifact).mkdir(parents=True, exist_ok=True)
                subprocess.run(["import", "-window", "root", str(pathlib.Path(artifact) / "people.png")])
            print((root / "desktop.log").read_text(), file=sys.stderr)
            raise


def main():
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        write_mailbox(root / "mail")
        run(root)
    print("桌面联系人列表验收通过")


if __name__ == "__main__":
    main()
